//! Command palette items and ranking (pure, unit tested).

use crate::forms::DialogRequest;
use crate::keys;
use crate::status::provider_label;
use mlc_protocol::*;
use mlc_ui_kit::{FuzzyMatch, fuzzy_match, icons};
use mlc_ui_state::StoreState;

/// What happens when an item is confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    OpenRoom(Room),
    Dialog(DialogRequest),
    Panel(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaletteGroup {
    Room = 0,
    Agent = 1,
    Command = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    /// Main text (highlighted on match): `#general`, a thread title, an agent name, a command.
    pub label: String,
    /// Context: category / forum / provider. Also searched.
    pub detail: String,
    pub icon: &'static str,
    /// The color name a person gave a text channel's icon (`None` = the default tone).
    pub icon_color: Option<String>,
    pub action: PaletteAction,
    pub group: PaletteGroup,
    pub attention: bool,
    pub unread: u32,
    /// Last activity, for the empty-query order.
    pub recency: Millis,
}

/// A ranked result: `index` into the item list, highlight `positions` are
/// byte offsets into the item's `label`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranked {
    pub index: usize,
    pub score: i64,
    pub positions: Vec<usize>,
}

/// Last activity from the room's metadata (kept for every room, loaded or
/// not), never from its history.
fn room_recency(state: &StoreState, room: Room, fallback: Millis) -> Millis {
    state.room_last_activity(room).unwrap_or(fallback).max(fallback)
}

/// Every room, agent and create-command reachable from the palette.
pub fn palette_items(state: &StoreState) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    for cat in &state.categories {
        for ch in state.channels_of(cat.id) {
            match ch.kind {
                ChannelKind::Text => {
                    let room = Room::channel(ch.id);
                    items.push(PaletteItem {
                        label: format!("#{}", ch.name),
                        detail: cat.name.clone(),
                        icon: icons::channel_icon(ch.icon.as_deref()),
                        icon_color: ch.icon_color.clone(),
                        action: PaletteAction::OpenRoom(room),
                        group: PaletteGroup::Room,
                        attention: state.room_needs_attention(room),
                        unread: state.unread.get(&room).copied().unwrap_or(0),
                        recency: room_recency(state, room, ch.created_ms),
                    });
                }
                ChannelKind::Forum => {
                    for t in state.threads_of(ch.id) {
                        let room = Room::thread(ch.id, t.id);
                        items.push(PaletteItem {
                            label: t.title.clone(),
                            detail: format!("{} › {}", cat.name, ch.name),
                            icon: icons::THREAD,
                            icon_color: None,
                            action: PaletteAction::OpenRoom(room),
                            group: PaletteGroup::Room,
                            attention: state.room_needs_attention(room),
                            unread: state.unread.get(&room).copied().unwrap_or(0),
                            recency: room_recency(state, room, t.updated_ms),
                        });
                    }
                }
            }
        }
    }
    for a in state.agents_sorted(None) {
        let room_title = state.room_title(a.room);
        let cat = state.category(a.category).map(|c| c.name.as_str()).unwrap_or("");
        items.push(PaletteItem {
            label: a.spec.name.clone(),
            detail: format!("{} · {} · {}", provider_label(&a.spec.provider), cat, room_title),
            icon: icons::AGENT,
            icon_color: None,
            action: PaletteAction::OpenRoom(a.room),
            group: PaletteGroup::Agent,
            attention: state.room_needs_attention(a.room),
            unread: 0,
            recency: a.created_ms,
        });
    }
    // Commands.
    let cmd = |label: String, detail: String, icon: &'static str, req: DialogRequest| PaletteItem {
        label,
        detail,
        icon,
        icon_color: None,
        action: PaletteAction::Dialog(req),
        group: PaletteGroup::Command,
        attention: false,
        unread: 0,
        recency: 0,
    };
    let sel_cat = state.selected_category.or_else(|| state.categories.first().map(|c| c.id));
    items.push(cmd(
        "New agent…".into(),
        keys::label("secondary-n"),
        icons::SPARK,
        DialogRequest::SpawnAgent {
            category: sel_cat,
            forum: None,
        },
    ));
    items.push(cmd(
        "Add project…".into(),
        keys::label("secondary-shift-n"),
        icons::FOLDER,
        DialogRequest::NewCategory,
    ));
    if let Some(cat) = sel_cat.and_then(|id| state.category(id)) {
        items.push(cmd(
            "New text channel…".into(),
            cat.name.clone(),
            icons::HASH,
            DialogRequest::NewChannel {
                category: cat.id,
                kind: ChannelKind::Text,
            },
        ));
        items.push(cmd(
            "New forum…".into(),
            cat.name.clone(),
            icons::FORUM,
            DialogRequest::NewChannel {
                category: cat.id,
                kind: ChannelKind::Forum,
            },
        ));
    }
    if let Some(forum) = state
        .selected_room
        .and_then(|r| state.channel(r.channel))
        .filter(|c| c.kind == ChannelKind::Forum)
    {
        items.push(cmd(
            format!("New post in {}…", forum.name),
            String::new(),
            icons::PLUS,
            DialogRequest::NewPost { forum: forum.id },
        ));
    }
    // Panel commands (offered only when the app handles the kind, see
    // `palette::available`). Their shortcut details are the live bindings of
    // the app's `PanelShortcuts` (`palette::catalog`): nav binds none of them.
    for (kind, label, detail, icon) in [
        ("terminal", "Open terminal", "", icons::TERMINAL),
        #[cfg(target_os = "macos")]
        ("simulator", "Open Simulator", "", "\u{e1e0}"),
        ("files", "Browse files", "", icons::FOLDER_OPEN),
        ("sidebar", "Show projects", "", icons::SIDEBAR),
        ("agents", "Show agents", "", icons::AGENT),
        ("orchestration", "Orchestrate agents", "", icons::PROCESS_TREE),
        ("approvals", "Review permissions", "", icons::SHIELD),
        ("outbox", "Delivery queue", "", icons::REPLY),
        ("diff", "Review changes", "Diff", icons::DIFF),
        ("symbols", "Find symbols", "", icons::SYMBOL),
        ("gallery", "Review generated images", "Gallery", icons::IMAGE),
        ("processes", "Show processes", "", icons::PROCESS_TREE),
        ("daemons", "Show daemons", "", icons::GEAR),
    ] {
        items.push(PaletteItem {
            label: label.into(),
            detail: detail.into(),
            icon,
            icon_color: None,
            action: PaletteAction::Panel(kind),
            group: PaletteGroup::Command,
            attention: false,
            unread: 0,
            recency: 0,
        });
    }
    items
}

/// Score boosts on top of the fuzzy score.
const LABEL_BONUS: i64 = 100;
const ATTENTION_BONUS: i64 = 40;
const UNREAD_BONUS: i64 = 10;
const SELECTED_PENALTY: i64 = 30;
const COMMAND_PENALTY: i64 = 10;

fn is_selected(item: &PaletteItem, selected: Option<Room>) -> bool {
    matches!(item.action, PaletteAction::OpenRoom(r) if Some(r) == selected) && item.group == PaletteGroup::Room
}

/// Match `query` against an item: label first (positions usable for
/// highlighting), else `detail + " " + label` (positions mapped back to the
/// label part).
pub fn match_item(query: &str, item: &PaletteItem) -> Option<FuzzyMatch> {
    if let Some(mut m) = fuzzy_match(query, &item.label) {
        m.score += LABEL_BONUS;
        return Some(m);
    }
    if item.detail.is_empty() {
        return None;
    }
    let combined = format!("{} {}", item.detail, item.label);
    let offset = item.detail.len() + 1;
    fuzzy_match(query, &combined).map(|m| FuzzyMatch {
        score: m.score,
        positions: m.positions.into_iter().filter(|p| *p >= offset).map(|p| p - offset).collect(),
    })
}

/// Rank items. Empty query: rooms needing attention first, then rooms and
/// agents by recent activity (the selected room last), commands at the end.
/// Otherwise: fuzzy score plus boosts (attention, unread), best first; ties
/// keep the empty-query order.
pub fn rank_items(query: &str, items: &[PaletteItem], selected: Option<Room>) -> Vec<Ranked> {
    rank_matching(query, items, selected, |_| true)
}

/// Filter before sorting or fuzzy matching, retaining original indices for activation.
pub(super) fn rank_matching(
    query: &str,
    items: &[PaletteItem],
    selected: Option<Room>,
    include: impl Fn(&PaletteItem) -> bool,
) -> Vec<Ranked> {
    let mut base: Vec<usize> = (0..items.len()).filter(|&i| include(&items[i])).collect();
    base.sort_by(|&a, &b| {
        let (ia, ib) = (&items[a], &items[b]);
        let ka = (
            ia.group == PaletteGroup::Command,
            !ia.attention,
            is_selected(ia, selected),
            ia.group,
        );
        let kb = (
            ib.group == PaletteGroup::Command,
            !ib.attention,
            is_selected(ib, selected),
            ib.group,
        );
        ka.cmp(&kb).then(ib.recency.cmp(&ia.recency))
    });
    if query.trim().is_empty() {
        return base
            .into_iter()
            .map(|index| Ranked {
                index,
                score: 0,
                positions: Vec::new(),
            })
            .collect();
    }
    let mut out: Vec<Ranked> = base
        .into_iter()
        .filter_map(|index| {
            let item = &items[index];
            let m = match_item(query, item)?;
            let mut score = m.score;
            if item.attention {
                score += ATTENTION_BONUS;
            }
            if item.unread > 0 {
                score += UNREAD_BONUS;
            }
            if is_selected(item, selected) {
                score -= SELECTED_PENALTY;
            }
            if item.group == PaletteGroup::Command {
                score -= COMMAND_PENALTY;
            }
            Some(Ranked {
                index,
                score,
                positions: m.positions,
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.score));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::fixture;

    fn labels(items: &[PaletteItem], ranked: &[Ranked]) -> Vec<String> {
        ranked.iter().map(|r| items[r.index].label.clone()).collect()
    }

    #[test]
    fn items_cover_rooms_agents_and_contextual_commands() {
        let mut f = fixture();
        let items = palette_items(&f.state);
        assert!(items.iter().any(|i| i.label == "#general" && i.detail == "alpha"));
        assert!(items.iter().any(|i| i.label == "#random"));
        assert_eq!(items.iter().filter(|i| i.icon == icons::THREAD).count(), f.threads.len());
        let agent = items.iter().find(|i| i.group == PaletteGroup::Agent).unwrap();
        assert_eq!(agent.label, "Atlas");
        assert_eq!(agent.action, PaletteAction::OpenRoom(Room::channel(f.general)));
        assert!(
            items
                .iter()
                .any(|i| i.action == PaletteAction::Dialog(DialogRequest::NewCategory))
        );
        assert!(items.iter().any(|i| matches!(
            i.action,
            PaletteAction::Dialog(DialogRequest::NewChannel {
                kind: ChannelKind::Forum,
                ..
            })
        )));
        assert!(
            !items
                .iter()
                .any(|i| matches!(i.action, PaletteAction::Dialog(DialogRequest::NewPost { .. })))
        );

        f.state.select_room(Some(Room::thread(f.forum, f.threads[0])));
        let items = palette_items(&f.state);
        assert!(
            items
                .iter()
                .any(|i| i.action == PaletteAction::Dialog(DialogRequest::NewPost { forum: f.forum }))
        );
    }

    #[test]
    fn commands_include_contextual_panels_without_duplicates() {
        let items = palette_items(&fixture().state);
        for kind in [
            "sidebar",
            "terminal",
            "files",
            "agents",
            "approvals",
            "outbox",
            "orchestration",
            "diff",
            "symbols",
            "gallery",
            "processes",
            "daemons",
        ] {
            assert_eq!(
                items
                    .iter()
                    .filter(|i| i.group == PaletteGroup::Command && i.action == PaletteAction::Panel(kind))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn empty_query_order() {
        let mut f = fixture();
        f.state.select_room(Some(Room::channel(f.general)));
        let items = palette_items(&f.state);
        let ranked = rank_items("", &items, f.state.selected_room);
        assert_eq!(ranked.len(), items.len());
        let l = labels(&items, &ranked);
        // Most recent thread first, commands last, selected room after other rooms.
        assert_eq!(l[0], "task 7");
        assert!(items[ranked.last().unwrap().index].group == PaletteGroup::Command);
        let gen_pos = l.iter().position(|x| x == "#general").unwrap();
        let rnd_pos = l.iter().position(|x| x == "#random").unwrap();
        assert!(gen_pos > rnd_pos);
    }

    #[test]
    fn fuzzy_scoring() {
        let f = fixture();
        let items = palette_items(&f.state);
        let ranked = rank_items("gen", &items, None);
        assert_eq!(items[ranked[0].index].label, "#general");
        assert_eq!(ranked[0].positions, vec![1, 2, 3]);

        // Detail matches: category + title.
        let ranked = rank_items("alpha task 3", &items, None);
        assert_eq!(items[ranked[0].index].label, "task 3");
        assert!(!ranked[0].positions.is_empty());
        assert!(ranked[0].positions.iter().all(|p| *p < "task 3".len()));

        // Attention boost wins ties between equally good matches.
        let mut items2 = items.clone();
        let i6 = items2.iter().position(|i| i.label == "task 6").unwrap();
        items2[i6].attention = true;
        let ranked = rank_items("task", &items2, None);
        assert_eq!(items2[ranked[0].index].label, "task 6");

        assert!(rank_items("zzzz", &items, None).is_empty());
        let ranked = rank_items("review images", &items, None);
        assert_eq!(items[ranked[0].index].action, PaletteAction::Panel("gallery"));
        let ranked = rank_items("new agent", &items, None);
        assert_eq!(items[ranked[0].index].label, "New agent…");
    }
}
