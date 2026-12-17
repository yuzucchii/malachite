//! The fixed action set behind `on-click="action arg…"`.
//!
//! Parsing never fails: an unknown action or a wrong argument count is kept
//! as an error inside [`ActionSpec`] and the button renders disabled with the
//! message as its tooltip.

use std::time::Duration;

use mlc_protocol::{AgentId, ChannelId, Room, ThreadId};

use crate::bind::{Scope, Template};

/// Action names and their argument shapes (for docs and error messages).
pub const ACTIONS: &[(&str, &str)] = &[
    ("select_room", "<room-id>"),
    ("send_message", "<text…>"),
    ("stop_agent", "<agent-id>"),
    ("open_widget", "<kind>"),
    ("sz_kill", "<pid>"),
    ("sz_extend", "<pid> <duration>"),
    ("sz_ack", "<pid>"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    SelectRoom,
    SendMessage,
    StopAgent,
    OpenWidget,
    SzKill,
    SzExtend,
    SzAck,
}

/// A parsed `on-click` value: the action and its argument templates.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionSpec {
    pub source: String,
    pub kind: Result<ActionKind, String>,
    pub args: Vec<Template>,
}

/// A fully bound action, ready to run.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    SelectRoom(Room),
    /// Sent to the selected room.
    SendMessage(String),
    StopAgent(AgentId),
    OpenWidget(String),
    SzKill(u32),
    SzExtend(u32, Duration),
    SzAck(u32),
}

fn usage(name: &str) -> String {
    let args = ACTIONS.iter().find(|(n, _)| *n == name).map(|(_, a)| *a).unwrap_or("");
    format!("usage: {name} {args}")
}

/// Split on whitespace, honouring "double" and 'single' quotes.
pub fn tokenize(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_tok = true;
            }
            None if c.is_whitespace() => {
                if in_tok {
                    out.push(std::mem::take(&mut cur));
                    in_tok = false;
                }
            }
            None => {
                cur.push(c);
                in_tok = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote".into());
    }
    if in_tok {
        out.push(cur);
    }
    Ok(out)
}

/// Parse an `on-click` value.
pub fn parse_action(src: &str) -> ActionSpec {
    let source = src.to_string();
    let fail = |e: String| ActionSpec { source: source.clone(), kind: Err(e), args: Vec::new() };
    let toks = match tokenize(src) {
        Ok(t) => t,
        Err(e) => return fail(format!("on-click: {e}")),
    };
    let Some((name, rest)) = toks.split_first() else { return fail("on-click is empty".into()) };
    let kind = match name.as_str() {
        "select_room" => ActionKind::SelectRoom,
        "send_message" => ActionKind::SendMessage,
        "stop_agent" => ActionKind::StopAgent,
        "open_widget" => ActionKind::OpenWidget,
        "sz_kill" => ActionKind::SzKill,
        "sz_extend" => ActionKind::SzExtend,
        "sz_ack" => ActionKind::SzAck,
        other => {
            let known: Vec<&str> = ACTIONS.iter().map(|(n, _)| *n).collect();
            return fail(format!("unknown action `{other}` (known: {})", known.join(", ")));
        }
    };
    let ok = match kind {
        ActionKind::SendMessage => !rest.is_empty(),
        ActionKind::SzExtend => rest.len() == 2,
        _ => rest.len() == 1,
    };
    if !ok {
        return fail(usage(name));
    }
    let mut args = Vec::with_capacity(rest.len());
    for t in rest {
        match Template::parse(t) {
            Ok(t) => args.push(t),
            Err(e) => return fail(format!("{name}: {e}")),
        }
    }
    ActionSpec { source, kind: Ok(kind), args }
}

/// `<channel>` or `<channel>/<thread>` (ULIDs; `ch_`/`th_` prefixes accepted).
pub fn parse_room_id(s: &str) -> Option<Room> {
    let s = s.trim();
    match s.split_once('/') {
        Some((c, t)) => Some(Room::thread(c.parse::<ChannelId>().ok()?, t.parse::<ThreadId>().ok()?)),
        None => Some(Room::channel(s.parse::<ChannelId>().ok()?)),
    }
}

/// The room id format used by the snapshot (`rooms[].id`, `selection.room`, …).
pub fn room_id(room: Room) -> String {
    match room.thread {
        Some(t) => format!("{}/{}", room.channel, t),
        None => room.channel.to_string(),
    }
}

/// "500ms", "90s", "10m", "2h", "1d", "1h30m", or bare seconds.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<f64>() {
        return (n.is_finite() && n >= 0.0).then(|| Duration::from_secs_f64(n));
    }
    let mut total = 0f64;
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let n: f64 = num.parse().ok()?;
        num.clear();
        let unit = match c {
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            's' => 1.0,
            'm' => 60.0,
            'h' => 3600.0,
            'd' => 86400.0,
            _ => return None,
        };
        total += n * unit;
        any = true;
    }
    if !num.is_empty() || !any {
        return None;
    }
    (total.is_finite() && total < 1e9).then(|| Duration::from_secs_f64(total))
}

fn pid(s: &str) -> Result<u32, String> {
    s.trim().parse::<u32>().ok().filter(|p| *p > 0).ok_or_else(|| format!("`{s}` is not a pid"))
}

/// Bind an action's arguments against `scope`.
pub fn resolve_action(spec: &ActionSpec, scope: &Scope<'_>) -> Result<Action, String> {
    let kind = spec.kind.clone()?;
    let args: Vec<String> = spec.args.iter().map(|t| t.render(scope)).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
    Ok(match kind {
        ActionKind::SelectRoom => {
            Action::SelectRoom(parse_room_id(arg(0)).ok_or_else(|| format!("`{}` is not a room id", arg(0)))?)
        }
        ActionKind::SendMessage => {
            let text = args.join(" ");
            if text.trim().is_empty() {
                return Err("send_message: the text is empty".into());
            }
            Action::SendMessage(text)
        }
        ActionKind::StopAgent => Action::StopAgent(
            arg(0).trim().parse::<AgentId>().map_err(|_| format!("`{}` is not an agent id", arg(0)))?,
        ),
        ActionKind::OpenWidget => {
            let k = arg(0).trim();
            if k.is_empty() {
                return Err("open_widget: the kind is empty".into());
            }
            Action::OpenWidget(k.to_string())
        }
        ActionKind::SzKill => Action::SzKill(pid(arg(0))?),
        ActionKind::SzAck => Action::SzAck(pid(arg(0))?),
        ActionKind::SzExtend => Action::SzExtend(
            pid(arg(0))?,
            parse_duration(arg(1)).ok_or_else(|| format!("`{}` is not a duration (e.g. 10m, 90s, 1h)", arg(1)))?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tokenizes_with_quotes() {
        assert_eq!(tokenize("a  'b c' \"d\"").unwrap(), vec!["a", "b c", "d"]);
        assert!(tokenize("a 'b").is_err());
        assert_eq!(tokenize("  ").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn parses_actions() {
        let a = parse_action("select_room {room}");
        assert_eq!(a.kind, Ok(ActionKind::SelectRoom));
        assert_eq!(a.args.len(), 1);
        assert!(parse_action("nuke_everything").kind.unwrap_err().contains("unknown action `nuke_everything`"));
        assert!(parse_action("sz_extend 12").kind.unwrap_err().contains("usage: sz_extend <pid> <duration>"));
        assert!(parse_action("stop_agent").kind.is_err());
        assert!(parse_action("").kind.is_err());
        assert!(parse_action("open_widget {x").kind.is_err());
        assert_eq!(parse_action("send_message hello there").args.len(), 2);
    }

    #[test]
    fn resolves_actions() {
        let ch = ChannelId::new();
        let th = ThreadId::new();
        let ag = AgentId::new();
        let root = json!({"room": format!("{ch}/{th}"), "agent": ag.to_string(), "pid": 4242, "who": "Atlas"});
        let s = Scope::new(&root);
        let r = |src: &str| resolve_action(&parse_action(src), &s);
        assert_eq!(r("select_room {room}"), Ok(Action::SelectRoom(Room::thread(ch, th))));
        assert_eq!(r(&format!("select_room {ch}")), Ok(Action::SelectRoom(Room::channel(ch))));
        assert_eq!(r("stop_agent {agent}"), Ok(Action::StopAgent(ag)));
        assert_eq!(r("send_message hi {who}, status?"), Ok(Action::SendMessage("hi Atlas, status?".into())));
        assert_eq!(r("open_widget processes"), Ok(Action::OpenWidget("processes".into())));
        assert_eq!(r("sz_kill {pid}"), Ok(Action::SzKill(4242)));
        assert_eq!(r("sz_ack {pid}"), Ok(Action::SzAck(4242)));
        assert_eq!(r("sz_extend {pid} 10m"), Ok(Action::SzExtend(4242, Duration::from_secs(600))));
        assert!(r("sz_extend {pid} soon").unwrap_err().contains("not a duration"));
        assert!(r("select_room {missing}").unwrap_err().contains("not a room id"));
        assert!(r("sz_kill {who}").unwrap_err().contains("not a pid"));
    }

    #[test]
    fn durations_and_room_ids() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_duration("10x"), None);
        assert_eq!(parse_duration("10"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("m"), None);
        let room = Room::thread(ChannelId::new(), ThreadId::new());
        assert_eq!(parse_room_id(&room_id(room)), Some(room));
        assert_eq!(parse_room_id("nope"), None);
    }
}
