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
    /// A text channel of a project.
    Room = 0,
    /// A post of a forum.
    Thread = 1,
    Agent = 2,
    Command = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    /// Main text (highlighted on match): `#general`, a thread title, an agent name, a command.
    pub label: String,
    /// Context: category / forum / provider. Also searched.
    pub detail: String,
    /// Name of the project it belongs to (empty for a command).
    pub project: String,
    /// Several projects have a room or agent of this name, so the project is the label and the name the detail.
    pub by_project: bool,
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
                        project: cat.name.clone(),
                        by_project: false,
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
                            project: cat.name.clone(),
                            by_project: false,
                            icon: icons::THREAD,
                            icon_color: None,
                            action: PaletteAction::OpenRoom(room),
                            group: PaletteGroup::Thread,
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
        let cat = state.category(a.category).map(|c| c.name.as_str()).unwrap_or("");
        let provider = provider_label(&a.spec.provider);
        items.push(PaletteItem {
            label: a.spec.name.clone(),
            detail: if a.spec.model == "mock" { cat.to_owned() } else { format!("{cat} · {provider}") },
            project: cat.to_owned(),
            by_project: false,
            icon: icons::AGENT,
            icon_color: None,
            action: PaletteAction::OpenRoom(a.room),
            group: PaletteGroup::Agent,
            attention: state.room_needs_attention(a.room),
            unread: 0,
            recency: a.created_ms,
        });
    }
    lead_with_project(&mut items);
    // Commands.
    let cmd = |label: String, detail: String, icon: &'static str, req: DialogRequest| PaletteItem {
        label,
        detail,
        project: String::new(),
        by_project: false,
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
        ("outbox", "Delivery queue", "", icons::OUTBOX),
        ("diff", "Review changes", "Diff", icons::DIFF),
        ("symbols", "Find symbols", "", icons::SYMBOL),
        ("gallery", "Review generated images", "Gallery", icons::IMAGE),
        ("processes", "Show processes", "", icons::PROCESSES),
        ("daemons", "Show daemons", "", icons::DAEMON),
    ] {
        items.push(PaletteItem {
            label: label.into(),
            detail: detail.into(),
            project: String::new(),
            by_project: false,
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

/// Every project has its own `#coordinator`: a list of twenty equal names says nothing. Rooms (and agents) that share
/// their name with another one are listed by their project, and the name becomes the detail.
fn lead_with_project(items: &mut [PaletteItem]) {
    let mut seen: std::collections::HashMap<(PaletteGroup, String), usize> = Default::default();
    let named = |i: &PaletteItem| matches!(i.group, PaletteGroup::Room | PaletteGroup::Agent) && !i.project.is_empty();
    for item in items.iter().filter(|i| named(i)) {
        *seen.entry((item.group, item.label.to_lowercase())).or_default() += 1;
    }
    for item in items.iter_mut().filter(|i| named(i)) {
        if seen[&(item.group, item.label.to_lowercase())] > 1 {
            item.detail = std::mem::replace(&mut item.label, item.project.clone());
            item.by_project = true;
            if item.group == PaletteGroup::Room {
                item.icon = icons::FOLDER;
            }
        }
    }
}

/// One line of the result list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteLine {
    /// A section: its name and how many results it has.
    Header(String, usize),
    /// Position in the ranked results.
    Result(usize),
}

/// Rooms and threads under "Recent", before anything is typed.
const RECENT: usize = 6;

/// Put the ranked results in sections and say where the headers go. Everything (`scope` "") is split by kind: what
/// needs the person first, then what they last used; once something is typed, the section with the best match leads.
/// Threads are split by project. The other scopes hold one kind and get no headers.
pub(super) fn sections(scope: &str, query: &str, items: &[PaletteItem], ranked: Vec<Ranked>) -> (Vec<Ranked>, Vec<PaletteLine>) {
    let typed = !query.trim().is_empty();
    if !matches!(scope, "" | "/") {
        let lines = (0..ranked.len()).map(PaletteLine::Result).collect();
        return (ranked, lines);
    }
    let mut recent = 0;
    let mut groups: Vec<(u8, String, Vec<Ranked>)> = Vec::new();
    let mut at: std::collections::HashMap<String, usize> = Default::default();
    for r in ranked {
        let item = &items[r.index];
        let place = matches!(item.group, PaletteGroup::Room | PaletteGroup::Thread);
        let (order, name) = if scope == "/" {
            (0, item.project.as_str())
        } else if item.attention {
            (0, "Needs you")
        } else if !typed && place && recent < RECENT {
            recent += 1;
            (1, "Recent")
        } else {
            match item.group {
                PaletteGroup::Room => (2, "Rooms"),
                PaletteGroup::Agent => (3, "Agents"),
                PaletteGroup::Command => (4, "Commands"),
                PaletteGroup::Thread => (5, "Threads"),
            }
        };
        let ix = *at.entry(name.to_owned()).or_insert_with(|| {
            groups.push((if typed { 0 } else { order }, name.to_owned(), Vec::new()));
            groups.len() - 1
        });
        groups[ix].2.push(r);
    }
    groups.sort_by_key(|g| g.0);
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    for (_, name, list) in groups {
        lines.push(PaletteLine::Header(name, list.len()));
        for r in list {
            lines.push(PaletteLine::Result(out.len()));
            out.push(r);
        }
    }
    (out, lines)
}

/// Score boosts on top of the fuzzy score.
const LABEL_BONUS: i64 = 100;
const ATTENTION_BONUS: i64 = 40;
const UNREAD_BONUS: i64 = 10;
const SELECTED_PENALTY: i64 = 30;
const COMMAND_PENALTY: i64 = 10;

fn is_selected(item: &PaletteItem, selected: Option<Room>) -> bool {
    matches!(item.action, PaletteAction::OpenRoom(r) if Some(r) == selected) && matches!(item.group, PaletteGroup::Room | PaletteGroup::Thread)
}

/// Match `query` against an item: label first (positions usable for
/// highlighting), else `detail + " " + label` (positions mapped back to the
/// label part).
pub fn match_item(query: &str, item: &PaletteItem) -> Option<FuzzyMatch> {
    if let Some(mut m) = fuzzy_match(query, &item.label) {
        m.score += LABEL_BONUS;
        return Some(m);
    }
    // Its own name, shown as the detail: as good a match, just not one to highlight in the label.
    if item.by_project && let Some(m) = fuzzy_match(query, &item.detail) {
        return Some(FuzzyMatch { score: m.score + LABEL_BONUS, positions: Vec::new() });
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
            ia.group == PaletteGroup::Agent,
        );
        let kb = (
            ib.group == PaletteGroup::Command,
            !ib.attention,
            is_selected(ib, selected),
            ib.group == PaletteGroup::Agent,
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

    /// Twenty projects with a `#coordinator` each are told apart by their project, and still found by the name.
    #[test]
    fn rooms_with_the_same_name_are_listed_by_project() {
        let mut f = fixture();
        let mut other = f.state.categories[0].clone();
        other.id = CategoryId::new();
        other.name = "beta".into();
        let mut room = f.state.channel(f.general).unwrap().clone();
        room.id = ChannelId::new();
        room.category = other.id;
        f.state.upsert_category(other);
        f.state.upsert_channel(room);
        let items = palette_items(&f.state);
        let rooms: Vec<_> = items.iter().filter(|i| i.group == PaletteGroup::Room).collect();
        for project in ["alpha", "beta"] {
            assert!(rooms.iter().any(|i| i.label == project && i.detail == "#general" && i.by_project), "{rooms:?}");
        }
        assert!(rooms.iter().any(|i| i.label == "#random" && !i.by_project), "a name of its own stays the label");
        let found = labels(&items, &rank_items("general", &items, None));
        assert!(found[..2].iter().all(|l| l == "alpha" || l == "beta"), "{found:?}");
        assert_eq!(labels(&items, &rank_items("beta", &items, None))[0], "beta");
    }

    #[test]
    fn results_come_in_sections() {
        let f = fixture();
        let items = palette_items(&f.state);
        let split = |scope: &str, query: &str, include: &dyn Fn(&PaletteItem) -> bool| {
            sections(scope, query, &items, rank_matching(query, &items, None, include))
        };
        let headers = |lines: &[PaletteLine]| {
            lines.iter().filter_map(|l| if let PaletteLine::Header(name, n) = l { Some((name.clone(), *n)) } else { None }).collect::<Vec<_>>()
        };
        let (ranked, lines) = split("", "", &|_| true);
        let names: Vec<_> = headers(&lines).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names[0], "Recent");
        assert!(names.contains(&"Commands".to_string()));
        assert_eq!((ranked.len(), headers(&lines).iter().map(|h| h.1).sum::<usize>()), (items.len(), items.len()));
        // Every result is on exactly one line, in order.
        let shown: Vec<_> = lines.iter().filter_map(|l| if let PaletteLine::Result(ix) = l { Some(*ix) } else { None }).collect();
        assert_eq!(shown, (0..ranked.len()).collect::<Vec<_>>());
        // The best match leads whatever its kind, and threads are split by project.
        let (ranked, lines) = split("", "gen", &|_| true);
        assert_eq!((items[ranked[0].index].label.as_str(), headers(&lines)[0].0.as_str()), ("#general", "Rooms"));
        let (_, lines) = split("/", "", &|i| i.group == PaletteGroup::Thread);
        assert_eq!(headers(&lines), [("alpha".to_string(), f.threads.len())]);
        assert!(headers(&split("#", "", &|i| i.group == PaletteGroup::Room).1).is_empty());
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
