//! Parser, binding and resolution tests (no GPUI): valid files, errors with
//! line numbers, templates, list/if, actions, and the shipped example.

use mlc_protocol::{AgentId, ChannelId, Room};
use mlc_ui_kdl::ast::{NodeKind, Variant};
use mlc_ui_kdl::*;
use serde_json::{Value, json};

fn parse(src: &str) -> WidgetDoc { parse_widget(src).unwrap_or_else(|e| panic!("parse failed: {e}\n{src}")) }

fn err(src: &str) -> ParseError {
    match parse_widget(src) {
        Ok(d) => panic!("expected an error, got {d:?}"),
        Err(e) => e,
    }
}

/// Flatten the resolved tree into (kind, text) pairs for easy assertions.
fn flat(n: &RNode, out: &mut Vec<(String, String)>) {
    match n {
        RNode::Col { children, .. } | RNode::Row { children, .. } => {
            out.push((if matches!(n, RNode::Col { .. }) { "col" } else { "row" }.into(), String::new()));
            for c in children {
                flat(c, out);
            }
        }
        RNode::Text { text, .. } => out.push(("text".into(), text.clone())),
        RNode::Badge { text, .. } => out.push(("badge".into(), text.clone())),
        RNode::Dot { color, .. } => out.push(("dot".into(), color.clone().unwrap_or_default())),
        RNode::Button { label, .. } => out.push(("button".into(), label.clone())),
        RNode::Divider { .. } => out.push(("divider".into(), String::new())),
        RNode::Spacer { .. } => out.push(("spacer".into(), String::new())),
    }
}

fn texts(r: &Resolved) -> Vec<String> {
    let mut v = Vec::new();
    flat(&r.root, &mut v);
    v.into_iter().filter(|(k, _)| k == "text" || k == "badge" || k == "button").map(|(_, t)| t).collect()
}

fn buttons(n: &RNode, out: &mut Vec<(String, Result<Action, String>)>) {
    match n {
        RNode::Col { children, .. } | RNode::Row { children, .. } => children.iter().for_each(|c| buttons(c, out)),
        RNode::Button { label, action, .. } => out.push((label.clone(), action.clone())),
        _ => {}
    }
}

/// The keys of the nodes that have one, from the root down.
fn keys(n: &RNode, out: &mut Vec<String>) {
    let (RNode::Col { style, .. }
    | RNode::Row { style, .. }
    | RNode::Text { style, .. }
    | RNode::Badge { style, .. }
    | RNode::Dot { style, .. }
    | RNode::Button { style, .. }
    | RNode::Divider { style }
    | RNode::Spacer { style }) = n;
    out.extend(style.key.clone());
    if let RNode::Col { children, .. } | RNode::Row { children, .. } = n {
        children.iter().for_each(|c| keys(c, out));
    }
}

fn snapshot() -> (Value, ChannelId, AgentId) {
    let ch = ChannelId::new();
    let ag = AgentId::new();
    let snap = json!({
        "selection": {"room": ch.to_string(), "room_title": "#general"},
        "agents": [
            {"id": ag.to_string(), "name": "Atlas", "status": "thinking", "active": true, "room": ch.to_string(), "tags": ["rust", "ui"]},
            {"id": AgentId::new().to_string(), "name": "Quill", "status": "stopped", "active": false, "room": ch.to_string(), "tags": []},
        ],
        "procs": [{"pid": 4242, "command": "cargo test", "mem_bytes": 1610612736u64, "state": "overdue"}],
        "counts": {"agents": 2},
        "budget": null,
    });
    (snap, ch, ag)
}

#[test]
fn parses_a_full_widget() {
    let doc = parse(
        r#"
        widget "Agents ({agents|len})" icon="◉" padding="md" {
            row gap=4 align="center" justify="between" {
                text "Agents" size="lg" weight="bold"
                spacer
                badge bind="counts.agents" color="accent"
            }
            divider
            list bind="agents" as="a" limit=10 empty="none" {
                row {
                    dot color="{a.status}"
                    text "{a.name}" grow=#true truncate=#true mono=#true
                    button "Stop" on-click="stop_agent {a.id}" variant="danger"
                }
            }
            if bind="selection.room" eq="x" {
                text "selected"
                else {
                    text "other"
                }
            }
        }
        "#,
    );
    assert_eq!(doc.icon.as_deref(), Some("◉"));
    assert!(doc.title.is_some());
    assert_eq!(doc.body.len(), 4);
    let NodeKind::Row(kids) = &doc.body[0].kind else { panic!("row expected") };
    assert_eq!(kids.len(), 3);
    assert_eq!(doc.body[0].line, 3);
    let NodeKind::List { alias, limit, children, .. } = &doc.body[2].kind else { panic!("list expected") };
    assert_eq!(alias.as_deref(), Some("a"));
    assert_eq!(*limit, Some(10));
    let NodeKind::Row(row) = &children[0].kind else { panic!() };
    let NodeKind::Button { variant, action, .. } = &row[2].kind else { panic!() };
    assert_eq!(*variant, Variant::Danger);
    assert_eq!(action.as_ref().unwrap().kind, Ok(ActionKind::StopAgent));
    let NodeKind::If { then, otherwise, cond } = &doc.body[3].kind else { panic!() };
    assert_eq!((then.len(), otherwise.len()), (1, 1));
    assert!(cond.eq.is_some());
}

#[test]
fn top_level_nodes_without_widget() {
    let doc = parse("text \"a\"\ntext \"b\"\n");
    assert!(doc.title.is_none());
    assert_eq!(doc.body.len(), 2);
    assert_eq!(doc.body[1].line, 2);
}

#[test]
fn errors_name_the_line() {
    let e = err("col {\n  text \"ok\"\n  txet \"typo\"\n}\n");
    assert_eq!(e.line, 3, "{e}");
    assert!(e.message.contains("unknown node `txet`"), "{e}");
    assert!(e.to_string().starts_with("line 3"), "{e}");

    let e = err("row {\n  text \"x\" colour=\"red\"\n}");
    assert_eq!(e.line, 2);
    assert!(e.message.contains("unknown property `colour`"), "{e}");

    let e = err("text \"x\" color=\"chartreuse\"");
    assert!(e.message.contains("unknown color `chartreuse`"), "{e}");

    let e = err("\n\ntext \"{name\"");
    assert_eq!(e.line, 3);
    assert!(e.message.contains("unclosed"), "{e}");

    let e = err("text \"{name|wat}\"");
    assert!(e.message.contains("unknown filter `wat`"), "{e}");

    // KDL syntax errors carry the line too, with a v2 hint for v1 booleans.
    let e = err("col {\n  text \"a\"\n  text \"b\" truncate=true\n}");
    assert_eq!(e.line, 3, "{e}");
    assert!(e.message.contains("#true"), "{e}");

    let e = err("col {\n  text \"unterminated\n}");
    assert!(e.line >= 2, "{e}");

    let e = err("list { text \"x\" }");
    assert!(e.message.contains("needs bind"), "{e}");

    let e = err("if { text \"x\" }");
    assert!(e.message.contains("exactly one of bind"), "{e}");

    let e = err("if bind=\"a\" {\n else { text \"b\" }\n text \"c\"\n}");
    assert_eq!(e.line, 2);
    assert!(e.message.contains("last child"), "{e}");

    let e = err("text \"a\"\nwidget { }");
    assert!(e.message.contains("only top-level"), "{e}");

    let e = err("divider { text \"x\" }");
    assert!(e.message.contains("cannot have children"), "{e}");

    let e = err("button \"x\" variant=\"huge\"");
    assert!(e.message.contains("unknown variant"), "{e}");
}

#[test]
fn unknown_actions_are_not_parse_errors() {
    let doc = parse("button \"Nuke\" on-click=\"rm_rf /\"");
    let r = resolve(&doc, &json!({}));
    let mut b = Vec::new();
    buttons(&r.root, &mut b);
    assert_eq!(b.len(), 1);
    let e = b[0].1.clone().unwrap_err();
    assert!(e.contains("unknown action `rm_rf`"), "{e}");
    assert!(e.starts_with("line 1"), "{e}");
}

#[test]
fn templates_and_bindings_resolve() {
    let (snap, ch, ag) = snapshot();
    let doc = parse(
        r#"
        widget "Agents ({agents|len})" {
            text "Room: {selection.room_title}"
            text bind="counts.agents"
            text "{procs.0.mem_bytes|bytes} / {missing|default:n/a} / {{x}}"
            list bind="agents" {
                row {
                    dot color="{status}"
                    text "{$index}: {name}"
                    list bind="tags" { badge "{.}" }
                    button "Open" on-click="select_room {room}"
                    button "Stop" on-click="stop_agent {id}"
                }
            }
        }
        "#,
    );
    let r = resolve(&doc, &snap);
    assert_eq!(r.title.as_deref(), Some("Agents (2)"));
    let t = texts(&r);
    assert_eq!(
        t,
        vec![
            "Room: #general",
            "2",
            "1.5 GiB / n/a / {x}",
            "0: Atlas",
            "rust",
            "ui",
            "Open",
            "Stop",
            "1: Quill",
            "Open",
            "Stop",
        ]
    );
    let mut b = Vec::new();
    buttons(&r.root, &mut b);
    assert_eq!(b[0].1, Ok(Action::SelectRoom(Room::channel(ch))));
    assert_eq!(b[1].1, Ok(Action::StopAgent(ag)));
    let mut all = Vec::new();
    flat(&r.root, &mut all);
    let dots: Vec<&str> = all.iter().filter(|(k, _)| k == "dot").map(|(_, c)| c.as_str()).collect();
    assert_eq!(dots, vec!["thinking", "stopped"]);
}

#[test]
fn if_else_and_comparisons() {
    let (snap, _, _) = snapshot();
    let doc = parse(
        r#"
        list bind="agents" as="a" {
            if bind="a.active" { text "{a.name} running" ; else { text "{a.name} idle" } }
            if bind="a.status" eq="thinking" { badge "busy" }
            if bind="a.status" ne="thinking" { badge "calm" }
            if not="a.tags" { text "no tags" }
        }
        if bind="budget" { text "has budget" }
        if not="budget" { text "no budget" }
        "#,
    );
    let r = resolve(&doc, &snap);
    assert_eq!(texts(&r), vec!["Atlas running", "busy", "Quill idle", "calm", "no tags", "no budget"]);
}

#[test]
fn lists_limit_and_empty() {
    let snap = json!({"xs": (0..700).collect::<Vec<_>>(), "none": []});
    let r = resolve(&parse("list bind=\"xs\" limit=3 { text \"{.}\" }"), &snap);
    assert_eq!(texts(&r), vec!["0", "1", "2"]);
    let r = resolve(&parse("list bind=\"none\" empty=\"Nothing here\" { text \"{.}\" }"), &snap);
    assert_eq!(texts(&r), vec!["Nothing here"]);
    // Unbounded lists stop at MAX_LIST_ITEMS with a summary line.
    let r = resolve(&parse("list bind=\"xs\" { text \"{.}\" }"), &snap);
    let t = texts(&r);
    assert_eq!(t.len(), mlc_ui_kdl::resolve::MAX_LIST_ITEMS + 1);
    assert_eq!(t.last().unwrap(), "… 200 more");
}

#[test]
fn node_cap_truncates() {
    let snap = json!({"xs": (0..500).collect::<Vec<_>>()});
    let r = resolve(&parse("list bind=\"xs\" { list bind=\"$.xs\" { text \"x\" } }"), &snap);
    assert!(r.truncated);
}

#[test]
fn action_args_are_bound_per_item() {
    let snap = json!({"procs": [{"pid": 10}, {"pid": 11}], "selection": {"room": null}});
    let doc = parse(
        r#"
        list bind="procs" {
            button "Kill" on-click="sz_kill {pid}"
            button "Extend" on-click="sz_extend {pid} 10m"
        }
        button "Hello" on-click="send_message hi there"
        button "Open" on-click="open_widget processes"
        button "Bad room" on-click="select_room {selection.room}"
        button "Nothing"
        "#,
    );
    let r = resolve(&doc, &snap);
    let mut b = Vec::new();
    buttons(&r.root, &mut b);
    let acts: Vec<Result<Action, String>> = b.into_iter().map(|(_, a)| a).collect();
    use std::time::Duration;
    assert_eq!(acts[0], Ok(Action::SzKill(10)));
    assert_eq!(acts[1], Ok(Action::SzExtend(10, Duration::from_secs(600))));
    assert_eq!(acts[2], Ok(Action::SzKill(11)));
    assert_eq!(acts[4], Ok(Action::SendMessage("hi there".into())));
    assert_eq!(acts[5], Ok(Action::OpenWidget("processes".into())));
    assert!(acts[6].as_ref().unwrap_err().contains("not a room id"));
    assert!(acts[7].as_ref().unwrap_err().contains("no on-click"));
}

#[test]
fn shipped_example_parses_and_resolves() {
    let src = include_str!("../examples/agents.kdl");
    let doc = parse(src);
    assert!(doc.title.is_some());
    let (snap, _, _) = snapshot();
    let mut snap = snap;
    snap["counts"] = json!({"agents": 2, "active_agents": 1, "busy_agents": 1, "permissions": 0});
    let r = resolve(&doc, &snap);
    assert_eq!(r.title.as_deref(), Some("Agents (1 active)"));
    assert!(texts(&r).iter().any(|t| t == "Atlas"));
}

#[test]
fn snapshot_hash_is_stable_and_sensitive() {
    let (a, _, _) = snapshot();
    let b = a.clone();
    assert_eq!(snapshot_hash(&a), snapshot_hash(&b));
    let mut c = a.clone();
    c["agents"][0]["name"] = json!("Atlas2");
    assert_ne!(snapshot_hash(&a), snapshot_hash(&c));
}

/// The element ids of the boxes that scroll (and of what has a tooltip) come from these keys: rows that the data adds
/// before a box must not make it another box, or it would start at the top again.
#[test]
fn a_box_is_known_by_its_place_in_the_file_not_by_the_data_before_it() {
    let doc = parse(
        r#"
        list bind="agents" {
            row { dot tooltip="{name}"; text "{name}" }
        }
        if bind="busy" {
            col scroll=#true { text "busy" }
            else { col scroll=#true { text "idle" } }
        }
        row { text "no tooltip"; col scroll=#true { text "log" } }
        "#,
    );
    let keys_of = |agents: usize, busy: bool| {
        let agents: Vec<Value> = (0..agents).map(|i| json!({ "name": format!("a{i}") })).collect();
        let mut out = Vec::new();
        keys(&resolve(&doc, &json!({ "agents": agents, "busy": busy })).root, &mut out);
        out
    };
    assert_eq!(keys_of(1, true), ["root", "0.0.0.0", "1.0.0", "2.1"]);
    assert_eq!(keys_of(3, true), ["root", "0.0.0.0", "0.1.0.0", "0.2.0.0", "1.0.0", "2.1"], "more agents, the same boxes");
    assert_eq!(keys_of(0, false), ["root", "1.1.0", "2.1"], "the other branch is another box");
}

/// The bullet of docs/ARCHITECTURE.md is the reference that agents of the system category get in their README
/// (`mlc-daemon/src/system.rs`). It named an action that does not exist.
#[test]
fn the_documented_actions_are_the_ones_that_exist() {
    let arch = include_str!("../../../docs/ARCHITECTURE.md");
    let bullet = arch.split("* **mlc-ui-kdl**").nth(1).expect("the bullet").split("\n* **").next().unwrap();
    let actions = bullet.split("fixed set of actions:").nth(1).expect("the actions").split("\n  * ").next().unwrap();
    let named: Vec<&str> = actions.split('`').skip(1).step_by(2).map(|a| a.split(' ').next().unwrap()).collect();
    assert_eq!(named, ACTIONS.iter().map(|(n, _)| *n).collect::<Vec<_>>());
}
