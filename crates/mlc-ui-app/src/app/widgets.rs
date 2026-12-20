//! Translate workspace selections into the state each widget already saves:
//! the launcher's per-kind targets and the tab a reveal should pick.
use gpui::App;
use mlc_protocol::{ChannelKind, Room};
use mlc_ui_state::AppStore;
use mlc_ui_workspace::{Dock, TabId, WidgetTarget};
use serde_json::{Value, json};

/// Kinds pinned to a project with `{"category": id}`.
const PROJECT_KINDS: [&str; 7] = ["diff", "symbols", "agents", "files", "orchestration", "terminal", "gallery"];

/// Launcher targets (`WidgetTargets`): "Follow selection" plus one entry per
/// pinnable scope, using the keys the widgets save (`room` for chat, `forum`
/// for forum, `category` for project views, `scope: "all"` for agents).
pub(super) fn targets(kind: &str, cx: &App) -> Vec<WidgetTarget> {
    if kind != "chat" && kind != "forum" && kind != "skills" && !PROJECT_KINDS.contains(&kind) {
        return vec![];
    }
    let Some(store) = AppStore::try_global(cx) else { return vec![] };
    let s = store.read(cx);
    let mut result = vec![WidgetTarget {
        label: "Follow selection".into(),
        detail: match kind {
            "chat" => s.selected_room.map(|room| s.room_title(room)),
            "forum" => mlc_ui_nav::focused_forum(cx).and_then(|id| s.channel(id)).map(|ch| ch.name.clone()),
            _ => mlc_ui_chat::effective_category(s, None).and_then(|id| s.category(id)).map(|project| project.name.clone()),
        }
        .unwrap_or_default(),
        state: Value::Null,
    }];
    if kind == "skills" {
        // The first target follows the selected room's agent; the others pin one agent's shelf.
        result[0].detail = s.selected_room.and_then(|room| s.agent_in_room(room)).map(|a| a.spec.name.clone()).unwrap_or_default();
        for project in &s.categories {
            for a in s.agents_sorted(Some(project.id)) {
                result.push(WidgetTarget { label: a.spec.name.clone(), detail: project.name.clone(), state: json!({"agent": a.id.to_string()}) });
            }
        }
        return result;
    }
    if kind == "agents" {
        result.push(WidgetTarget { label: "All projects".into(), detail: String::new(), state: json!({"scope": "all"}) });
    }
    if kind == "terminal" {
        // Listed by the launcher (after the open ones and the projects) when other terminals exist;
        // `new` is not saved: the instance opens like "Follow selection" and has its own sessions.
        let new = WidgetTarget { label: "New terminal".into(), detail: String::new(), state: json!({"new": true}) };
        result.extend(s.categories.iter().map(|project| WidgetTarget {
            label: project.name.clone(),
            detail: String::new(),
            state: json!({"category": project.id.to_string()}),
        }));
        result.push(new);
        return result;
    }
    for project in &s.categories {
        if PROJECT_KINDS.contains(&kind) {
            result.push(WidgetTarget {
                label: project.name.clone(),
                detail: String::new(),
                state: json!({"category": project.id.to_string()}),
            });
            continue;
        }
        for channel in s.channels_of(project.id) {
            let room_target =
                |room: Room| WidgetTarget { label: s.room_title(room), detail: project.name.clone(), state: json!({"room": room}) };
            match (kind, channel.kind) {
                ("chat", ChannelKind::Text) => result.push(room_target(Room::channel(channel.id))),
                ("chat", ChannelKind::Forum) => {
                    result.extend(s.threads_of(channel.id).iter().map(|thread| room_target(Room::thread(channel.id, thread.id))))
                }
                ("forum", ChannelKind::Forum) => result.push(WidgetTarget {
                    label: channel.name.clone(),
                    detail: project.name.clone(),
                    state: json!({"forum": channel.id.to_string()}),
                }),
                _ => {}
            }
        }
    }
    result
}

/// The tab a reveal of `kind` should show: one pinned to the current
/// selection (forum, or the project for project views), else the first one
/// following the selection, else the first tab of the kind. Hidden tabs count
/// (matched by their saved state).
pub(super) fn matching_tab(dock: &Dock, kind: &str, cx: &App) -> Option<TabId> {
    let store = AppStore::try_global(cx);
    let selected: Option<(&str, String)> = store.as_ref().and_then(|store| {
        let s = store.read(cx);
        match kind {
            "forum" => mlc_ui_nav::focused_forum(cx).map(|id| ("forum", id.to_string())),
            "diff" | "symbols" | "files" | "orchestration" | "terminal" | "gallery" => {
                mlc_ui_chat::effective_category(s, None).map(|id| ("category", id.to_string()))
            }
            "skills" => s.selected_room.and_then(|room| s.agent_in_room(room)).map(|a| ("agent", a.id.to_string())),
            "agents" => s
                .selected_room
                .and_then(|room| s.category_of_room(room))
                .or(s.selected_category)
                .map(|id| ("category", id.to_string())),
            _ => None,
        }
    });
    let key = match kind {
        "forum" => "forum",
        "skills" => "agent",
        k if PROJECT_KINDS.contains(&k) => "category",
        _ => return dock.find_tab_by_kind(kind),
    };
    let mut follower = None;
    let mut first = None;
    for tab in dock.tabs().into_iter().filter(|t| t.kind_str() == kind) {
        first.get_or_insert(tab.id());
        let state = tab.save_state(cx);
        match state.get(key).and_then(Value::as_str) {
            Some(id) if selected.as_ref().is_some_and(|(_, sel)| sel == id) => return Some(tab.id()),
            Some(_) => {}
            None if state.get("scope").and_then(Value::as_str) != Some("all") => {
                follower.get_or_insert(tab.id());
            }
            None => {}
        }
    }
    follower.or(first)
}
