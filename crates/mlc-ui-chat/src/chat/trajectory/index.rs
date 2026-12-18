//! Map the flat protocol history to virtual rows without copying any output.
use super::{HashSet, ListOffset, ListState, MessageId, ToolStatus, TrajectoryEntry, TrajectoryKind};
use mlc_protocol::PermissionResolution;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Filter {
    #[default]
    All,
    Tools,
    Changes,
    Review,
}

impl Filter {
    pub(super) const OPTIONS: [Self; 4] = [Self::All, Self::Tools, Self::Changes, Self::Review];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Tools => "Tools",
            Self::Changes => "Commits",
            Self::Review => "Review",
        }
    }

    fn matches(self, event: &TrajectoryKind) -> bool {
        match self {
            Self::All => !matches!(event, TrajectoryKind::Prompt { .. }),
            Self::Tools => matches!(event, TrajectoryKind::Tool { .. }),
            Self::Changes => matches!(event, TrajectoryKind::Commit { .. }),
            Self::Review => matches!(
                event,
                TrajectoryKind::Permission { .. }
                    | TrajectoryKind::TurnEnded { .. }
                    | TrajectoryKind::Tool {
                        status: ToolStatus::Error,
                        ..
                    }
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Line {
    Heading {
        first: usize,
        key: MessageId,
        count: usize,
        attention: bool,
    },
    Step {
        index: usize,
        key: (MessageId, Option<usize>),
        last: bool,
    },
}
impl Line {
    fn identity(&self) -> (bool, MessageId, Option<usize>) {
        match *self {
            Line::Heading { key, .. } => (true, key, None),
            Line::Step { key: (id, part), .. } => (false, id, part),
        }
    }
}

#[derive(Default)]
pub(crate) struct Activity {
    pub(super) filter: Filter,
    pub(super) folded: HashSet<MessageId>,
    pub(super) rows: Vec<Line>,
    pub(super) totals: [usize; 4],
}

impl Activity {
    pub(in crate::chat) fn step_count(&self) -> usize {
        self.totals[0]
    }

    /// Keep the active filter reachable even when a refresh drops its last match.
    pub(super) fn filters(&self) -> impl Iterator<Item = (usize, Filter, usize)> + '_ {
        Filter::OPTIONS.into_iter().enumerate().filter_map(|(i, filter)| {
            let count = self.totals[i];
            (count > 0 || filter == self.filter || filter == Filter::All).then_some((i, filter, count))
        })
    }

    pub(super) fn select_filter(&mut self, filter: Filter) {
        if self.filter != filter {
            self.filter = filter;
            // Collapsing the previous results must not hide every match of a new filter.
            self.folded.clear();
        }
    }

    fn project(&mut self, events: &[TrajectoryEntry]) -> Vec<Line> {
        let mut rows = Vec::with_capacity(events.len() + 1);
        self.totals = [0; 4];
        let mut first = 0;
        while first < events.len() {
            let key = events[first].msg_id;
            let mut count = 0;
            let mut attention = false;
            let mut end = first;
            while let Some(step) = events.get(end) {
                if end > first && matches!(step.kind, TrajectoryKind::Prompt { .. }) {
                    break;
                }
                for (n, filter) in Filter::OPTIONS.iter().enumerate() {
                    self.totals[n] += usize::from(filter.matches(&step.kind));
                }
                if self.filter.matches(&step.kind) {
                    count += 1;
                    attention |= matches!(
                        &step.kind,
                        TrajectoryKind::Permission {
                            resolution: PermissionResolution::Pending,
                            ..
                        } | TrajectoryKind::Tool {
                            status: ToolStatus::Error,
                            ..
                        } | TrajectoryKind::TurnEnded { failed: Some(_) }
                    );
                }
                end += 1;
            }
            if count > 0 || self.filter == Filter::All {
                rows.push(Line::Heading {
                    first,
                    key,
                    count,
                    attention,
                });
                if !self.folded.contains(&key) {
                    for (index, e) in events.iter().enumerate().take(end).skip(first) {
                        if self.filter.matches(&e.kind) {
                            count -= 1;
                            rows.push(Line::Step {
                                index,
                                key: (e.msg_id, e.part_ix),
                                last: count == 0,
                            });
                        }
                    }
                }
            }
            first = end;
        }
        rows
    }

    pub(in crate::chat) fn rebuild(&mut self, events: &[TrajectoryEntry], list: &ListState, reset: bool) {
        let rows = self.project(events);
        if reset {
            list.reset(rows.len());
        } else if self.rows != rows {
            let top = list.logical_scroll_top();
            let keep = self
                .rows
                .get(top.item_ix)
                .and_then(|old| rows.iter().position(|line| line.identity() == old.identity()));
            let prefix = self.rows.iter().zip(&rows).take_while(|(a, b)| a == b).count();
            list.splice(prefix..self.rows.len(), rows.len() - prefix);
            if let Some(item_ix) = keep
                && item_ix != top.item_ix
            {
                list.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: top.offset_in_item,
                })
            }
        }
        self.rows = rows;
    }

    pub(super) fn turns(&self) -> impl Iterator<Item = MessageId> + '_ {
        self.rows.iter().filter_map(|line| match line {
            Line::Heading { key, count, .. } if *count > 0 => Some(*key),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::Author;
    fn entry(kind: TrajectoryKind) -> TrajectoryEntry {
        TrajectoryEntry {
            msg_id: MessageId::new(),
            part_ix: Some(0),
            created_ms: 0,
            author: Author::Human,
            kind,
        }
    }
    fn prompt() -> TrajectoryEntry {
        entry(TrajectoryKind::Prompt { text: "Inspect".into() })
    }
    fn tool(status: ToolStatus) -> TrajectoryEntry {
        entry(TrajectoryKind::Tool {
            call_id: "id".into(),
            name: "grep".into(),
            summary: "ui".into(),
            status,
            output_preview: None,
        })
    }

    #[test]
    fn unavailable_filters_are_hidden_unless_selected() {
        let mut activity = Activity::default();
        activity.project(&[prompt(), tool(ToolStatus::Ok)]);
        assert_eq!(activity.step_count(), 1);
        assert_eq!(
            activity.filters().collect::<Vec<_>>(),
            [(0, Filter::All, 1), (1, Filter::Tools, 1)]
        );
        activity.filter = Filter::Review;
        activity.project(&[]);
        assert_eq!(
            activity.filters().collect::<Vec<_>>(),
            [(0, Filter::All, 0), (3, Filter::Review, 0)]
        );
    }

    #[test]
    fn groups_partial_first_turn_and_unanswered_prompt() {
        let events = [tool(ToolStatus::Ok), prompt(), tool(ToolStatus::Running), prompt()];
        let mut state = Activity::default();
        let rows = state.project(&events);
        assert_eq!(rows.len(), 5);
        assert!(matches!(rows[0], Line::Heading { first: 0, count: 1, .. }));
        assert!(matches!(rows[4], Line::Heading { first: 3, count: 0, .. }));
        assert_eq!(state.totals, [2, 2, 0, 0]);
    }
    #[test]
    fn filtering_preserves_prompt_and_only_marks_last_matching_step() {
        let events = [
            prompt(),
            tool(ToolStatus::Ok),
            prompt(),
            tool(ToolStatus::Error),
            tool(ToolStatus::Ok),
        ];
        let mut state = Activity {
            filter: Filter::Review,
            ..Default::default()
        };
        let rows = state.project(&events);
        assert!(matches!(
            rows[..],
            [
                Line::Heading {
                    first: 2,
                    count: 1,
                    attention: true,
                    ..
                },
                Line::Step {
                    index: 3,
                    last: true,
                    ..
                }
            ]
        ));
        assert_eq!(state.totals, [3, 3, 0, 1]);
        state.filter = Filter::Changes;
        assert!(state.project(&events).is_empty());
    }
    #[test]
    fn changing_filter_exposes_matching_steps_after_collapse_all() {
        let events = [prompt(), tool(ToolStatus::Error)];
        let mut state = Activity::default();
        state.folded.insert(events[0].msg_id);
        assert_eq!(state.project(&events).len(), 1);
        state.select_filter(Filter::Review);
        assert!(matches!(state.project(&events)[1], Line::Step { index: 1, .. }));
    }

    #[test]
    fn folded_turn_survives_older_history_and_keeps_counts() {
        let mut events = vec![prompt(), tool(ToolStatus::Ok)];
        let mut state = Activity::default();
        state.folded.insert(events[0].msg_id);
        events.insert(0, prompt());
        let rows = state.project(&events);
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[1], Line::Heading { first: 1, count: 1, .. }));
        assert_eq!(state.totals, [1, 1, 0, 0]);
    }
}
