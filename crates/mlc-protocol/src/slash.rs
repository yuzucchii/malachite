//! Slash commands typed in the composer (docs/specs/agentic-ui.md).
//!
//! ```text
//! /agent on @name              bring an agent online
//! /agent off @name [--confirm] take it offline (--confirm: even while busy)
//! /agent status                every agent with state and current task
//! /schedule add <when> "<command>" [#channel | @agent] "<label>"
//! /schedule list
//! /schedule remove <id> | pause <id> | resume <id>
//! /goal @name <goal> [until <when>]   keep an agent working toward a goal (docs/specs/autonomy.md §3)
//! /goal @name                         show its goal
//! /goal clear @name                   end it (also: /goal @name clear)
//! /goals                              every goal in this project
//! /nudge @name [<when>] ["message"]   a check-in on a timetable (default every 10 minutes)
//! /nudge @name off
//! /nudges                             every nudge in this project
//! ```
//!
//! `<when>` is English or cron ("every weekday at 9:30", "in 2 hours", `30 9 * * 1-5`), read by [`crate::when`]:
//! the words before the first quoted argument, so neither needs quotes (an old quoted cron still works).
//!
//! [`parse`] turns a line into a [`SlashCommand`]; it returns `None` for text
//! that is not one of these commands (so `/usr/bin is slow` stays a message).
//! Arguments are split on whitespace; `"…"` (with `\"` and `\\` escapes) and
//! `'…'` (literal) group words. Times are validated here.
//! [`SlashCommand::into_request`] maps a command onto the request the UI and
//! the CLI send.

use crate::ids::{CategoryId, ChannelId};
use crate::when::{When, jiff::Zoned};
use crate::Millis;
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
    /// `cron`: the timetable as cron (a one-time schedule holds its yearly cron); `when_text`: what was typed;
    /// `once_at_ms`: a one-time schedule's instant.
    ScheduleAdd { cron: String, command: String, target: SlashTarget, label: String, when_text: Option<String>, once_at_ms: Option<Millis> },
    ScheduleList,
    ScheduleRemove { id: ScheduleId },
    SchedulePause { id: ScheduleId },
    ScheduleResume { id: ScheduleId },
    /// `/goal @name <text> [until <when>]`: `until` is the English text (checked to be a one-time moment).
    GoalSet { name: String, text: String, until: Option<String> },
    /// `/goal @name`.
    GoalShow { name: String },
    /// `/goal clear @name` or `/goal @name clear`.
    GoalClear { name: String },
    /// `/goals`.
    Goals,
    /// `/nudge @name [<when>] ["message"]`: `every` is the English text (`None`: every 10 minutes).
    NudgeSet { name: String, every: Option<String>, message: Option<String> },
    /// `/nudge @name off`.
    NudgeOff { name: String },
    /// `/nudges`.
    Nudges,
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
    SlashHelp { usage: "/schedule add <when> \"<command>\" [#channel | @agent] \"<label>\"", about: "Run a bash command on a schedule (\"every weekday at 9:30\", \"in 2 hours\")" },
    SlashHelp { usage: "/schedule list", about: "Every schedule with its last run" },
    SlashHelp { usage: "/schedule remove <id>", about: "Delete a schedule" },
    SlashHelp { usage: "/schedule pause <id>", about: "Stop a schedule from firing" },
    SlashHelp { usage: "/schedule resume <id>", about: "Let a paused schedule fire again" },
    SlashHelp { usage: "/goal @name <goal> [until <when>]", about: "Keep an agent working until a goal is met" },
    SlashHelp { usage: "/goal clear @name", about: "End an agent's goal" },
    SlashHelp { usage: "/goals", about: "Every goal in this project" },
    SlashHelp { usage: "/nudge @name every 10 minutes [\"message\"]", about: "Check in on an agent on a timetable" },
    SlashHelp { usage: "/nudge @name off", about: "Stop nudging an agent" },
    SlashHelp { usage: "/nudges", about: "Every nudge in this project" },
];

const AGENT_USAGE: &str = "usage: /agent on @name | /agent off @name [--confirm] | /agent status";
const SCHEDULE_USAGE: &str =
    "usage: /schedule add <when> \"<command>\" [#channel | @agent] \"<label>\" | /schedule list | /schedule remove|pause|resume <id>";
const GOAL_USAGE: &str = "usage: /goal @name <goal> [until <when>] | /goal @name | /goal clear @name | /goals";
const NUDGE_USAGE: &str = "usage: /nudge @name [every 10 minutes] [\"message\"] | /nudge @name off | /nudges";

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

fn bare_name(a: &Arg) -> Option<String> {
    let t = a.text.trim();
    let name = t.strip_prefix('@').unwrap_or(t).trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn parse_goal(args: &[Arg], now: &Zoned) -> Result<SlashCommand, SlashError> {
    let which = || SlashError(format!("which agent? {GOAL_USAGE}"));
    let first = args.first().ok_or_else(|| SlashError(GOAL_USAGE.into()))?;
    if !first.quoted && first.text.eq_ignore_ascii_case("clear") {
        return match &args[1..] {
            [a] => Ok(SlashCommand::GoalClear { name: bare_name(a).ok_or_else(which)? }),
            [] => Err(which()),
            _ => Err(SlashError("/goal clear takes one agent".into())),
        };
    }
    let name = bare_name(first).ok_or_else(which)?;
    let rest = &args[1..];
    match rest {
        [] => return Ok(SlashCommand::GoalShow { name }),
        [a] if !a.quoted && a.text.eq_ignore_ascii_case("clear") => return Ok(SlashCommand::GoalClear { name }),
        _ => {}
    }
    // The last `until` whose remainder is a one-time moment ends the goal; otherwise it stays part of the goal.
    let mut until = None;
    let mut goal_end = rest.len();
    for i in (0..rest.len()).rev() {
        if rest[i].quoted || !rest[i].text.eq_ignore_ascii_case("until") || i + 1 >= rest.len() || i == 0 {
            continue;
        }
        let when = rest[i + 1..].iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join(" ");
        match crate::when::parse_at(&when, now) {
            Ok(When::Once { .. }) => {
                until = Some(when);
                goal_end = i;
                break;
            }
            Err(e) if e.0 == "That time has passed." => return Err(SlashError(format!("until {when}: {}", e.0))),
            _ => {}
        }
    }
    let text = rest[..goal_end].iter().map(|a| a.text.trim()).collect::<Vec<_>>().join(" ");
    if text.trim().is_empty() {
        return Err(SlashError(format!("say the goal ({GOAL_USAGE})")));
    }
    Ok(SlashCommand::GoalSet { name, text, until })
}

fn parse_nudge(args: &[Arg], now: &Zoned) -> Result<SlashCommand, SlashError> {
    let which = || SlashError(format!("which agent? {NUDGE_USAGE}"));
    let first = args.first().ok_or_else(|| SlashError(NUDGE_USAGE.into()))?;
    let name = bare_name(first).ok_or_else(which)?;
    let rest = &args[1..];
    if let [a] = rest
        && !a.quoted
        && a.text.eq_ignore_ascii_case("off")
    {
        return Ok(SlashCommand::NudgeOff { name });
    }
    // The timetable is the unquoted words; a quoted argument after them is the message.
    let split = rest.iter().position(|a| a.quoted).unwrap_or(rest.len());
    let when_words: Vec<&str> = rest[..split].iter().map(|a| a.text.as_str()).collect();
    let message = match &rest[split..] {
        [] => None,
        [m] => Some(m.text.trim().to_string()).filter(|m| !m.is_empty()),
        _ => return Err(SlashError(format!("put the message in one pair of quotes ({NUDGE_USAGE})"))),
    };
    let every = if when_words.is_empty() {
        None
    } else {
        let text = when_words.join(" ");
        match crate::when::parse_at(&text, now).map_err(|e| SlashError(e.0))? {
            When::Once { .. } => return Err(SlashError("a nudge repeats: say how often, like 'every 10 minutes' or 'every weekday at 9:30'".into())),
            When::Every(span) => {
                let mins = When::Every(span).every_minutes().unwrap_or(0);
                if mins < i64::from(crate::watch::MIN_NUDGE_MINUTES) {
                    return Err(SlashError(format!("nudges are at least {} minutes apart", crate::watch::MIN_NUDGE_MINUTES)));
                }
            }
            When::Calendar { .. } => {}
        }
        Some(text)
    };
    Ok(SlashCommand::NudgeSet { name, every, message })
}

fn parse_schedule(args: &[Arg], now: &Zoned) -> Result<SlashCommand, SlashError> {
    let sub = args.first().map(|a| a.text.to_lowercase());
    let rest = args.get(1..).unwrap_or(&[]);
    match sub.as_deref() {
        Some("add") => parse_add(rest, now),
        Some("list" | "ls") if rest.is_empty() => Ok(SlashCommand::ScheduleList),
        Some("list" | "ls") => Err(SlashError("/schedule list takes no arguments".into())),
        Some("remove" | "rm" | "delete") => Ok(SlashCommand::ScheduleRemove { id: schedule_id(rest, "remove")? }),
        Some("pause") => Ok(SlashCommand::SchedulePause { id: schedule_id(rest, "pause")? }),
        Some("resume") => Ok(SlashCommand::ScheduleResume { id: schedule_id(rest, "resume")? }),
        Some(other) => Err(SlashError(format!("unknown /schedule command `{other}` ({SCHEDULE_USAGE})"))),
        None => Err(SlashError(SCHEDULE_USAGE.into())),
    }
}

fn parse_add(args: &[Arg], now: &Zoned) -> Result<SlashCommand, SlashError> {
    const ADD: &str = "usage: /schedule add <when> \"<command>\" [#channel | @agent] \"<label>\"";
    if args.is_empty() {
        return Err(SlashError(ADD.into()));
    }
    // `<when>`: the words before the first quoted argument, or one quoted argument (the old form).
    let (when_text, args) = if args[0].quoted {
        (args[0].text.trim().to_string(), &args[1..])
    } else {
        let split = args.iter().position(|a| a.quoted).unwrap_or(args.len());
        (args[..split].iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join(" "), &args[split..])
    };
    let w = crate::when::parse_at(&when_text, now).map_err(|e| SlashError(format!("invalid schedule: {e}")))?;
    let cron = w.to_cron(now).map_err(|e| SlashError(format!("invalid schedule: {e}")))?;
    let once_at_ms = w.once_at_ms().map(|ms| ms.max(0) as Millis);
    // The rest is indexed from the command on.
    let args: Vec<Arg> = std::iter::once(Arg { text: String::new(), quoted: true }).chain(args.iter().cloned()).collect();
    let args = &args[..];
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
        cron,
        command: command.text.clone(),
        target,
        label: label.text.trim().to_string(),
        when_text: Some(when_text),
        once_at_ms,
    })
}

/// Parse a composer line. `None`: not a slash command (send it as a message). Times are read in the Mac's zone.
pub fn parse(input: &str) -> Option<Result<SlashCommand, SlashError>> { parse_at(input, &crate::when::local(crate::now_ms())) }

/// [`parse`] with a given "now" (tests pin one).
pub fn parse_at(input: &str, now: &Zoned) -> Option<Result<SlashCommand, SlashError>> {
    let line = input.trim();
    let rest = line.strip_prefix('/')?;
    let (word, args) = match rest.find(char::is_whitespace) {
        Some(p) => (&rest[..p], &rest[p..]),
        None => (rest, ""),
    };
    let word = word.to_lowercase();
    if !matches!(word.as_str(), "agent" | "schedule" | "goal" | "goals" | "nudge" | "nudges") {
        return None;
    }
    let args = match split_args(args) {
        Ok(a) => a,
        Err(e) => return Some(Err(e)),
    };
    Some(match word.as_str() {
        "agent" => parse_agent(&args),
        "schedule" => parse_schedule(&args, now),
        "goal" => parse_goal(&args, now),
        "nudge" => parse_nudge(&args, now),
        "goals" if args.is_empty() => Ok(SlashCommand::Goals),
        "nudges" if args.is_empty() => Ok(SlashCommand::Nudges),
        other => Err(SlashError(format!("/{other} takes no arguments"))),
    })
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
            SlashCommand::ScheduleAdd { cron, command, target, label, when_text, once_at_ms } => {
                let target = match target {
                    SlashTarget::None => ScheduleTarget::None,
                    SlashTarget::Channel(name) => ScheduleTarget::Channel {
                        channel: channel(&name).ok_or_else(|| SlashError(format!("there is no channel #{name} in this project")))?,
                    },
                    SlashTarget::Agent(name) => ScheduleTarget::Agent { agent: named(name) },
                };
                sz(SzRequest::ScheduleAdd { schedule: NewSchedule { cron, command, target, label, when_text, once_at_ms } })
            }
            SlashCommand::ScheduleList => sz(SzRequest::ScheduleList),
            SlashCommand::ScheduleRemove { id } => sz(SzRequest::ScheduleRemove { id }),
            SlashCommand::SchedulePause { id } => sz(SzRequest::SchedulePause { id }),
            SlashCommand::ScheduleResume { id } => sz(SzRequest::ScheduleResume { id }),
            SlashCommand::GoalSet { name, text, until } => Request::GoalSet { agent: named(name), text, until },
            SlashCommand::GoalShow { name } => Request::WatchList { category: None, agent: Some(named(name)) },
            SlashCommand::GoalClear { name } => Request::GoalClear { agent: named(name) },
            SlashCommand::Goals | SlashCommand::Nudges => Request::WatchList { category: Some(category), agent: None },
            SlashCommand::NudgeSet { name, every, message } => Request::NudgeSet { agent: named(name), every, message },
            SlashCommand::NudgeOff { name } => Request::NudgeOff { agent: named(name) },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::when::jiff::{civil::date, tz::TimeZone};

    /// Sunday 2026-12-20, 2:12 pm in New York.
    fn now() -> Zoned { date(2026, 12, 20).at(14, 12, 0, 0).to_zoned(TimeZone::get("America/New_York").unwrap()).unwrap() }
    fn at(d: i8, h: i8, m: i8) -> Millis { date(2026, 12, d).at(h, m, 0, 0).to_zoned(now().time_zone().clone()).unwrap().timestamp().as_millisecond() as Millis }
    fn ok(s: &str) -> SlashCommand { parse_at(s, &now()).expect("a command").unwrap_or_else(|e| panic!("{s}: {e}")) }
    fn err(s: &str) -> String { parse_at(s, &now()).expect("a command").unwrap_err().0 }
    fn add(cron: &str, command: &str, target: SlashTarget, label: &str, when: &str) -> SlashCommand {
        SlashCommand::ScheduleAdd { cron: cron.into(), command: command.into(), target, label: label.into(), when_text: Some(when.into()), once_at_ms: None }
    }

    #[test]
    fn not_commands_stay_messages() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("/usr/bin is slow"), None);
        assert_eq!(parse("/agents"), None);
        assert_eq!(parse("/goalkeeper is here"), None);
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
        assert_eq!(ok(r#"/schedule add "*/5 * * * *" "cargo test" "tests""#), add("*/5 * * * *", "cargo test", SlashTarget::None, "tests", "*/5 * * * *"));
        assert_eq!(
            ok(r#"/schedule add "0 9 * * mon-fri" 'echo "hi"' #general "morning hello""#),
            add("0 9 * * mon-fri", "echo \"hi\"", SlashTarget::Channel("general".into()), "morning hello", "0 9 * * mon-fri")
        );
        assert_eq!(
            ok(r#"/schedule add "0  0 * * *" "du -sh \"$HOME\"" @planner nightly"#),
            add("0 0 * * *", "du -sh \"$HOME\"", SlashTarget::Agent("planner".into()), "nightly", "0  0 * * *")
        );
        assert_eq!(ok("/schedule list"), SlashCommand::ScheduleList);
        assert_eq!(ok("/schedule remove 3"), SlashCommand::ScheduleRemove { id: ScheduleId(3) });
        assert_eq!(ok("/schedule pause #4"), SlashCommand::SchedulePause { id: ScheduleId(4) });
        assert_eq!(ok("/schedule resume 5"), SlashCommand::ScheduleResume { id: ScheduleId(5) });
    }

    /// autonomy.md §3.6: English and cron without quotes.
    #[test]
    fn schedule_add_in_english() {
        assert_eq!(
            ok(r#"/schedule add every weekday at 9:30 "cargo test" #general "tests""#),
            add("30 9 * * 1-5", "cargo test", SlashTarget::Channel("general".into()), "tests", "every weekday at 9:30")
        );
        assert_eq!(ok(r#"/schedule add */5 * * * * "x" "y""#), add("*/5 * * * *", "x", SlashTarget::None, "y", "*/5 * * * *"));
        assert_eq!(ok(r#"/schedule add every 10 minutes "x" "y""#), add("*/10 * * * *", "x", SlashTarget::None, "y", "every 10 minutes"));
        assert_eq!(
            ok(r#"/schedule add tomorrow at 3pm "x" @planner "y""#),
            SlashCommand::ScheduleAdd {
                cron: "0 15 21 12 *".into(),
                command: "x".into(),
                target: SlashTarget::Agent("planner".into()),
                label: "y".into(),
                when_text: Some("tomorrow at 3pm".into()),
                once_at_ms: Some(at(21, 15, 0)),
            }
        );
        assert!(err(r#"/schedule add every 90 minutes "x" "y""#).contains("every 1–30 min that divides an hour"));
        assert!(err(r#"/schedule add whenever "x" "y""#).starts_with("invalid schedule: I couldn't read 'whenever'"));
    }

    #[test]
    fn malformed_schedule_commands() {
        assert!(err("/schedule").starts_with("usage: /schedule add"));
        assert!(err("/schedule add").starts_with("usage: /schedule add"));
        assert_eq!(err(r#"/schedule add "61 * * * *" "x" "y""#), "invalid schedule: minute: 61 is out of range 0–59");
        assert!(err(r#"/schedule add "* * *" "x" "y""#).starts_with("invalid schedule: I couldn't read"));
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

    /// Every line of autonomy.md §3.1.
    #[test]
    fn goal_and_nudge_lines() {
        assert_eq!(
            ok("/goal @kitsune finish the Live2D rig and export the model until tomorrow at 6pm"),
            SlashCommand::GoalSet { name: "kitsune".into(), text: "finish the Live2D rig and export the model".into(), until: Some("tomorrow at 6pm".into()) }
        );
        assert_eq!(
            ok("/goal @kitsune finish the Live2D rig and export the model"),
            SlashCommand::GoalSet { name: "kitsune".into(), text: "finish the Live2D rig and export the model".into(), until: None }
        );
        // An `until` whose rest is not a moment stays part of the goal.
        assert_eq!(
            ok("/goal @kitsune keep trying until it works"),
            SlashCommand::GoalSet { name: "kitsune".into(), text: "keep trying until it works".into(), until: None }
        );
        assert_eq!(
            ok("/goal @kitsune wait until ci passes until tomorrow"),
            SlashCommand::GoalSet { name: "kitsune".into(), text: "wait until ci passes".into(), until: Some("tomorrow".into()) }
        );
        assert_eq!(ok("/goal @kitsune"), SlashCommand::GoalShow { name: "kitsune".into() });
        assert_eq!(ok("/goal clear @kitsune"), SlashCommand::GoalClear { name: "kitsune".into() });
        assert_eq!(ok("/goal @kitsune clear"), SlashCommand::GoalClear { name: "kitsune".into() });
        assert_eq!(ok("/goals"), SlashCommand::Goals);
        assert_eq!(
            ok(r#"/nudge @kitsune every 10 minutes "check CI and report""#),
            SlashCommand::NudgeSet { name: "kitsune".into(), every: Some("every 10 minutes".into()), message: Some("check CI and report".into()) }
        );
        assert_eq!(ok("/nudge @kitsune every 10 minutes"), SlashCommand::NudgeSet { name: "kitsune".into(), every: Some("every 10 minutes".into()), message: None });
        assert_eq!(ok("/nudge @kitsune"), SlashCommand::NudgeSet { name: "kitsune".into(), every: None, message: None });
        assert_eq!(
            ok("/nudge @kitsune every weekday at 9:30"),
            SlashCommand::NudgeSet { name: "kitsune".into(), every: Some("every weekday at 9:30".into()), message: None }
        );
        assert_eq!(ok("/nudge @kitsune off"), SlashCommand::NudgeOff { name: "kitsune".into() });
        assert_eq!(ok("/nudges"), SlashCommand::Nudges);
    }

    #[test]
    fn malformed_goal_and_nudge_lines() {
        assert!(err("/goal").starts_with("usage: /goal"));
        assert!(err("/goal clear").starts_with("which agent?"));
        assert_eq!(err("/goal clear @a @b"), "/goal clear takes one agent");
        assert_eq!(err("/goal @kitsune finish until 5 hours ago"), "until 5 hours ago: That time has passed.");
        assert_eq!(err("/goals all"), "/goals takes no arguments");
        assert!(err("/nudge").starts_with("usage: /nudge"));
        assert_eq!(err("/nudge @kitsune every 2 minutes"), "nudges are at least 5 minutes apart");
        assert!(err("/nudge @kitsune in 2 hours").starts_with("a nudge repeats"));
        assert!(err("/nudge @kitsune whenever").starts_with("I couldn't read"));
        assert!(err(r#"/nudge @kitsune every 10 minutes "a" "b""#).starts_with("put the message in one pair of quotes"));
        assert_eq!(err("/nudges x"), "/nudges takes no arguments");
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
        let named = |n: &str| AgentRef::Name { category: cat, name: n.into() };
        assert_eq!(
            ok("/goal @kitsune finish the rig until tomorrow at 6pm").into_request(cat, find).unwrap(),
            Request::GoalSet { agent: named("kitsune"), text: "finish the rig".into(), until: Some("tomorrow at 6pm".into()) }
        );
        assert_eq!(ok("/goal clear @kitsune").into_request(cat, find).unwrap(), Request::GoalClear { agent: named("kitsune") });
        assert_eq!(ok("/goals").into_request(cat, find).unwrap(), Request::WatchList { category: Some(cat), agent: None });
        assert_eq!(ok("/goal @kitsune").into_request(cat, find).unwrap(), Request::WatchList { category: None, agent: Some(named("kitsune")) });
        assert_eq!(
            ok("/nudge @kitsune every 15 min").into_request(cat, find).unwrap(),
            Request::NudgeSet { agent: named("kitsune"), every: Some("every 15 min".into()), message: None }
        );
        assert_eq!(ok("/nudge @kitsune off").into_request(cat, find).unwrap(), Request::NudgeOff { agent: named("kitsune") });
        let r = ok(r#"/schedule add tomorrow at 3pm "x" "y""#).into_request(cat, find).unwrap();
        let Request::Subzero { request: SzRequest::ScheduleAdd { schedule } } = r else { panic!("{r:?}") };
        assert_eq!((schedule.cron.as_str(), schedule.once_at_ms), ("0 15 21 12 *", Some(at(21, 15, 0))));
        assert!(schedule.validate().is_ok());
    }
}
