//! The direction arrows: pulling a widget one step in a direction, as pure tree operations
//! (`docs/specs/widgets.md` §3.3).
//!
//! Situation A (the pane holds one widget), `P` the pane, `d` the direction: find the nearest
//! ancestor split `R` along `d` in which the branch `c` holding `P` has a sibling on the `d`
//! side. If `c == P` the two swap (each keeps its size). If `P` sits inside a group `c` that is
//! stacked across `d`, `P` hops out of the group into `R`, taking half of `c`'s size. With no
//! such `R`, `P` docks to the window edge as a strip (disabled when it already is one).
//! Situation B (several tabs) is `split_out`, situation C (join the neighbour) is `join`.

use super::{Axis, Direction, Layout, Node, PaneId, SplitId, SplitNode, TabsNode};

/// Share of the window a pane docked to an edge takes.
pub const EDGE_FRACTION: f32 = 0.3;

/// What one arrow press does to the tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Pull {
    /// Exchange two children of `split` (their sizes travel with them).
    Swap { split: SplitId, a: usize, b: usize },
    /// Leave the group and become child number `at` of `into`.
    Hop { pane: PaneId, into: SplitId, at: usize },
    /// Become a strip along the window edge.
    DockEdge { pane: PaneId, edge: Direction },
}

impl<T> Layout<T> {
    /// Ancestors of `pane` from the root down: (split id, axis, index of the branch, children).
    fn ancestry(&self, pane: PaneId) -> Option<Vec<(SplitId, Axis, usize, usize)>> {
        fn walk<T>(n: &Node<T>, pane: PaneId, out: &mut Vec<(SplitId, Axis, usize, usize)>) -> bool {
            match n {
                Node::Tabs(t) => t.id == pane,
                Node::Split(s) => {
                    for (i, c) in s.children.iter().enumerate() {
                        out.push((s.id, s.axis, i, s.children.len()));
                        if walk(c, pane, out) {
                            return true;
                        }
                        out.pop();
                    }
                    false
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, pane, &mut out).then_some(out)
    }

    /// Whether `pane` already is a full-length strip on `edge`: the root pane, or a direct
    /// child of a root split along that edge's axis, at that end.
    pub fn spans_edge(&self, pane: PaneId, edge: Direction) -> bool {
        match &self.root {
            Node::Tabs(t) => t.id == pane,
            Node::Split(s) if s.axis == edge.axis() => {
                let end = if edge.is_after() { s.children.last() } else { s.children.first() };
                matches!(end, Some(Node::Tabs(t)) if t.id == pane)
            }
            Node::Split(_) => false,
        }
    }

    /// What pressing `d` on `pane` would do, or `None` when the arrow is disabled. Only for a
    /// pane with one widget; a tab group uses [`Layout::split_out`] / [`Layout::join`].
    pub fn pull_plan(&self, pane: PaneId, d: Direction) -> Option<Pull> {
        if self.pane(pane)?.items.len() != 1 {
            return None;
        }
        let chain = self.ancestry(pane)?;
        let last = chain.len().checked_sub(1);
        for (depth, &(split, axis, index, n)) in chain.iter().enumerate().rev() {
            if axis != d.axis() {
                continue;
            }
            let sibling = if d.is_after() { (index + 1 < n).then_some(index + 1) } else { index.checked_sub(1) };
            let Some(sibling) = sibling else { continue };
            return Some(if Some(depth) == last {
                Pull::Swap { split, a: index, b: sibling }
            } else {
                Pull::Hop { pane, into: split, at: if d.is_after() { index + 1 } else { index } }
            });
        }
        (!self.spans_edge(pane, d)).then_some(Pull::DockEdge { pane, edge: d })
    }

    /// Applies [`Layout::pull_plan`]. The pane stays the active one. Returns the plan applied,
    /// or `None` (and changes nothing) when the arrow is disabled.
    pub fn pull(&mut self, pane: PaneId, d: Direction) -> Option<Pull> {
        let plan = self.pull_plan(pane, d)?;
        match &plan {
            Pull::Swap { split, a, b } => {
                let s = self.root.find_split_mut(*split)?;
                s.children.swap(*a, *b);
                s.sizes.swap(*a, *b);
            }
            Pull::Hop { pane, into, at } => {
                let taken = self.root.remove_pane(*pane)?;
                let s = self.root.find_split_mut(*into)?;
                let branch = if d.is_after() { at - 1 } else { *at };
                let half = s.sizes[branch] / 2.0;
                s.sizes[branch] = half;
                s.children.insert(*at, Node::Tabs(taken));
                s.sizes.insert(*at, half);
                self.normalize();
            }
            Pull::DockEdge { pane, edge } => {
                if !self.dock_pane_to_edge(*pane, *edge) {
                    return None;
                }
            }
        }
        Some(plan)
    }

    /// Moves a whole pane (its tab group) to the window edge as a strip of
    /// [`EDGE_FRACTION`]. False when it already spans that edge or does not exist.
    pub fn dock_pane_to_edge(&mut self, pane: PaneId, edge: Direction) -> bool {
        if self.spans_edge(pane, edge) {
            return false;
        }
        let Some(taken) = self.root.remove_pane(pane) else { return false };
        self.normalize();
        self.attach_at_edge(taken, edge);
        true
    }

    /// Moves one item to the window edge as a strip: the whole pane when it is the pane's only
    /// item, otherwise the item in a new pane. Returns the pane holding it.
    pub fn dock_item_to_edge(&mut self, from: PaneId, index: usize, edge: Direction) -> Option<PaneId> {
        let len = self.pane(from)?.items.len();
        if index >= len {
            return None;
        }
        if len == 1 {
            return (self.dock_pane_to_edge(from, edge) || self.spans_edge(from, edge)).then_some(from);
        }
        let item = self.take_item_keep_pane(from, index)?;
        let id = PaneId(self.alloc());
        self.attach_at_edge(TabsNode { id, items: vec![item], active: 0 }, edge);
        self.active_pane = id;
        Some(id)
    }

    /// Moves a whole pane (its tab group) into a new position beside `target`, taking half of
    /// the target's size (a drag of the header). False when either is missing, they are the
    /// same, or the pane is the whole tree.
    pub fn move_pane_to_split(&mut self, pane: PaneId, target: PaneId, d: Direction) -> bool {
        if pane == target || self.pane(target).is_none() || self.pane(pane).is_none_or(|p| p.items.is_empty()) {
            return false;
        }
        let Some(mut taken) = self.root.remove_pane(pane) else { return false };
        self.normalize();
        // `split` makes the new position from one item; the rest of the group follows it.
        let first = taken.items.remove(0);
        let new = self.split(target, d, first).expect("target exists");
        if let Some(t) = self.root.find_pane_mut(new) {
            t.items.extend(taken.items);
            t.id = taken.id;
            t.active = taken.active.min(t.items.len() - 1);
        }
        self.active_pane = taken.id;
        true
    }

    /// Wraps the tree so `node` becomes a root-level strip on `edge`.
    fn attach_at_edge(&mut self, node: TabsNode<T>, edge: Direction) {
        let axis = edge.axis();
        let after = edge.is_after();
        let new = Node::Tabs(node);
        match &mut self.root {
            Node::Split(s) if s.axis == axis => {
                for size in s.sizes.iter_mut() {
                    *size *= 1.0 - EDGE_FRACTION;
                }
                if after {
                    s.children.push(new);
                    s.sizes.push(EDGE_FRACTION);
                } else {
                    s.children.insert(0, new);
                    s.sizes.insert(0, EDGE_FRACTION);
                }
            }
            _ => {
                let old = std::mem::replace(&mut self.root, Node::placeholder());
                let id = SplitId(self.alloc());
                let (children, sizes) = if after {
                    (vec![old, new], vec![1.0 - EDGE_FRACTION, EDGE_FRACTION])
                } else {
                    (vec![new, old], vec![EDGE_FRACTION, 1.0 - EDGE_FRACTION])
                };
                self.root = Node::Split(SplitNode { id, axis, children, sizes });
            }
        }
        self.normalize();
    }

    /// Situation B: the item at `index` leaves its tab group for a new pane on side `d`.
    pub fn split_out(&mut self, pane: PaneId, index: usize, d: Direction) -> Option<PaneId> {
        self.move_item_to_split(pane, index, pane, d)
    }

    /// Situation C: the item at `index` becomes a tab of the neighbouring pane in `d`.
    /// Returns that pane. The source pane closes if it is left empty.
    pub fn join(&mut self, pane: PaneId, index: usize, d: Direction) -> Option<PaneId> {
        let n = self.neighbor(pane, d)?;
        self.move_item(pane, index, n, usize::MAX).then_some(n)
    }

    /// Same shape and ids, every item converted (the dock simulates a move on minimum sizes).
    pub fn map_items<U>(&self, mut f: impl FnMut(&T) -> U) -> Layout<U> {
        fn walk<T, U>(n: &Node<T>, f: &mut impl FnMut(&T) -> U) -> Node<U> {
            match n {
                Node::Tabs(t) => Node::Tabs(TabsNode { id: t.id, items: t.items.iter().map(&mut *f).collect(), active: t.active }),
                Node::Split(s) => Node::Split(SplitNode {
                    id: s.id,
                    axis: s.axis,
                    children: s.children.iter().map(|c| walk(c, f)).collect(),
                    sizes: s.sizes.clone(),
                }),
            }
        }
        Layout { root: walk(&self.root, &mut f), active_pane: self.active_pane, next_id: self.next_id }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::TreeSnapshot;

    type L = Layout<&'static str>;

    fn leaf(items: &[&'static str]) -> TreeSnapshot<&'static str> {
        TreeSnapshot::tabs(items.to_vec())
    }

    /// The worked example of the spec: `H(Sidebar, V(Chat, Terminal), Agents)`.
    fn example() -> L {
        Layout::from_snapshot(
            TreeSnapshot::split(
                Axis::Horizontal,
                vec![
                    (0.2, leaf(&["sidebar"])),
                    (0.5, TreeSnapshot::split(Axis::Vertical, vec![(0.7, leaf(&["chat"])), (0.3, leaf(&["terminal"]))])),
                    (0.3, leaf(&["agents"])),
                ],
            ),
            0,
        )
    }

    fn shape(n: &Node<&'static str>) -> String {
        match n {
            Node::Tabs(t) => t.items.join("+"),
            Node::Split(s) => {
                let kids: Vec<String> = s.children.iter().map(shape).collect();
                format!("{}({})", if s.axis == Axis::Horizontal { "H" } else { "V" }, kids.join(" "))
            }
        }
    }

    fn pane_of(l: &L, name: &str) -> PaneId {
        l.find(|i| *i == name).map(|(p, _)| p).unwrap()
    }

    fn sizes(l: &L) -> Vec<f32> {
        match l.root() {
            Node::Split(s) => s.sizes.clone(),
            _ => vec![],
        }
    }

    fn sum_one(l: &L) {
        fn walk(n: &Node<&'static str>) {
            if let Node::Split(s) = n {
                assert!((s.sizes.iter().sum::<f32>() - 1.0).abs() < 1e-4, "{:?}", s.sizes);
                assert!(s.sizes.iter().all(|x| *x > 0.0));
                assert!(s.children.len() >= 2);
                s.children.iter().for_each(walk);
            }
        }
        walk(l.root());
    }

    #[test]
    fn the_spec_example_plays_out() {
        let mut l = example();
        let term = pane_of(&l, "terminal");
        // Right: hop out of the group into the root, right after it.
        assert!(matches!(l.pull_plan(term, Direction::Right), Some(Pull::Hop { .. })));
        l.pull(term, Direction::Right).unwrap();
        assert_eq!(shape(l.root()), "H(sidebar chat terminal agents)");
        sum_one(&l);
        // The group's size was split in two: chat and terminal each took half of 0.5.
        assert!((sizes(&l)[1] - 0.25).abs() < 1e-4 && (sizes(&l)[2] - 0.25).abs() < 1e-4);
        // From the original: Down is the window edge, so a strip along the bottom.
        let mut l = example();
        let term = pane_of(&l, "terminal");
        l.pull(term, Direction::Down).unwrap();
        assert_eq!(shape(l.root()), "V(H(sidebar chat agents) terminal)");
    }

    #[test]
    fn edge_swap_and_disabled_arrows() {
        let mut l = example();
        let (side, chat, agents) = (pane_of(&l, "sidebar"), pane_of(&l, "chat"), pane_of(&l, "agents"));
        // Sidebar Left: already a full-length strip on that edge.
        assert!(l.spans_edge(side, Direction::Left));
        assert_eq!(l.pull_plan(side, Direction::Left), None);
        let before = shape(l.root());
        assert_eq!(l.pull(side, Direction::Left), None);
        assert_eq!(shape(l.root()), before, "a disabled arrow changes nothing");
        // Sidebar Right swaps with the whole column; each keeps its own size.
        l.pull(side, Direction::Right).unwrap();
        assert_eq!(shape(l.root()), "H(V(chat terminal) sidebar agents)");
        assert_eq!(sizes(&l), vec![0.5, 0.2, 0.3]);
        // The opposite arrow undoes it exactly.
        l.pull(side, Direction::Left).unwrap();
        assert_eq!(shape(l.root()), "H(sidebar V(chat terminal) agents)");
        assert_eq!(sizes(&l), vec![0.2, 0.5, 0.3]);
        // Chat Up is the top of the column, but the group is not at the top edge as a strip.
        let plan = l.pull_plan(chat, Direction::Up);
        assert!(matches!(plan, Some(Pull::DockEdge { edge: Direction::Up, .. })), "{plan:?}");
        l.pull(chat, Direction::Up).unwrap();
        assert_eq!(shape(l.root()), "V(chat H(sidebar terminal agents))");
        sum_one(&l);
        // Now chat spans the top edge: Up is disabled, Down swaps with the row below.
        assert_eq!(l.pull_plan(chat, Direction::Up), None);
        l.pull(chat, Direction::Down).unwrap();
        assert_eq!(shape(l.root()), "V(H(sidebar terminal agents) chat)");
        // Agents Right is the right edge of the row it sits in, which is not a strip: dock.
        assert!(matches!(l.pull_plan(agents, Direction::Right), Some(Pull::DockEdge { .. })));
        assert_eq!(l.active_pane(), pane_of(&l, "sidebar"), "pulling never moves the active pane");
    }

    #[test]
    fn dock_to_edge_wraps_the_tree() {
        let mut l = example();
        let agents = pane_of(&l, "agents");
        assert!(l.spans_edge(agents, Direction::Right));
        assert_eq!(l.pull_plan(agents, Direction::Right), None);
        // Down: not a strip on the bottom edge (the root splits across it).
        l.pull(agents, Direction::Down).unwrap();
        assert_eq!(shape(l.root()), "V(H(sidebar V(chat terminal)) agents)");
        assert!((sizes(&l)[1] - EDGE_FRACTION).abs() < 1e-4);
        sum_one(&l);
        // Into a same-axis root: the strip joins the root row and the others shrink.
        let mut l = example();
        let term = pane_of(&l, "terminal");
        assert!(l.dock_pane_to_edge(term, Direction::Left));
        assert_eq!(shape(l.root()), "H(terminal sidebar chat agents)");
        assert!((sizes(&l)[0] - EDGE_FRACTION).abs() < 1e-4);
        sum_one(&l);
        // A lone pane next to another one docks by wrapping.
        let mut two = Layout::from_snapshot(TreeSnapshot::split(Axis::Vertical, vec![(0.5, leaf(&["a"])), (0.5, leaf(&["b"]))]), 0);
        let b = pane_of(&two, "b");
        assert_eq!(two.pull_plan(b, Direction::Down), None, "already the bottom strip");
        two.pull(b, Direction::Right).unwrap();
        assert_eq!(shape(two.root()), "H(a b)");
        // A single pane has nowhere to go.
        let one = Layout::from_snapshot(leaf(&["only"]), 0);
        for d in [Direction::Left, Direction::Right, Direction::Up, Direction::Down] {
            assert_eq!(one.pull_plan(one.pane_ids()[0], d), None);
        }
    }

    #[test]
    fn tab_groups_are_not_pulled_but_split_out_or_joined() {
        let mut l = Layout::from_snapshot(
            TreeSnapshot::split(Axis::Horizontal, vec![(0.5, leaf(&["a", "b"])), (0.5, leaf(&["c"]))]),
            0,
        );
        let group = pane_of(&l, "a");
        assert_eq!(l.pull_plan(group, Direction::Right), None);
        let out = l.split_out(group, 1, Direction::Down).unwrap();
        assert_eq!(l.pane(out).unwrap().items, vec!["b"]);
        assert_eq!(shape(l.root()), "H(V(a b) c)");
        // Join: `b` becomes a tab of the pane on its right.
        let target = l.join(out, 0, Direction::Right).unwrap();
        assert_eq!(l.pane(target).unwrap().items, vec!["c", "b"]);
        assert_eq!(shape(l.root()), "H(a c+b)");
        assert_eq!(l.join(target, 0, Direction::Right), None, "no neighbour on the right");
    }

    #[test]
    fn header_drop_moves_a_whole_pane() {
        let mut l = Layout::from_snapshot(
            TreeSnapshot::split(Axis::Horizontal, vec![(0.3, leaf(&["a"])), (0.4, leaf(&["b", "c"])), (0.3, leaf(&["d"]))]),
            0,
        );
        let (a, group, d) = (pane_of(&l, "a"), pane_of(&l, "b"), pane_of(&l, "d"));
        assert!(l.move_pane_to_split(a, d, Direction::Down));
        assert_eq!(shape(l.root()), "H(b+c V(d a))");
        sum_one(&l);
        assert_eq!(l.active_pane(), a);
        assert!(l.pane(a).is_some() && l.pane(group).is_some(), "ids survive");
        assert!(!l.move_pane_to_split(a, a, Direction::Left));
        assert!(!l.move_pane_to_split(PaneId(500), d, Direction::Left));
        // Window edge.
        let dropped = l.dock_item_to_edge(group, 1, Direction::Left).unwrap();
        assert_eq!(l.pane(dropped).unwrap().items, vec!["c"]);
        assert_eq!(l.pane(group).unwrap().items, vec!["b"]);
        assert_eq!(shape(l.root()), "H(c b V(d a))");
        sum_one(&l);
        assert_eq!(l.dock_item_to_edge(dropped, 0, Direction::Left), Some(dropped), "already there");
        assert_eq!(l.item_count(), 4);
    }

    #[test]
    fn random_pulls_never_lose_or_duplicate_a_widget() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut l = Layout::from_snapshot(
            TreeSnapshot::split(
                Axis::Vertical,
                vec![
                    (0.5, TreeSnapshot::split(Axis::Horizontal, vec![(0.3, leaf(&["a"])), (0.3, leaf(&["b"])), (0.4, leaf(&["c"]))])),
                    (0.2, leaf(&["d"])),
                    (0.3, TreeSnapshot::split(Axis::Horizontal, vec![(0.5, leaf(&["e"])), (0.5, leaf(&["f"]))])),
                ],
            ),
            0,
        );
        let dirs = [Direction::Left, Direction::Right, Direction::Up, Direction::Down];
        for _ in 0..600 {
            let panes = l.pane_ids();
            let pane = panes[(next() % panes.len() as u64) as usize];
            let d = dirs[(next() % 4) as usize];
            let planned = l.pull_plan(pane, d);
            let snapshot_before = shape(l.root());
            let applied = l.pull(pane, d);
            assert_eq!(planned, applied);
            if applied.is_none() {
                assert_eq!(shape(l.root()), snapshot_before);
            }
            let mut all: Vec<_> = l.items().into_iter().map(|(_, _, i)| *i).collect();
            all.sort();
            assert_eq!(all, vec!["a", "b", "c", "d", "e", "f"]);
            sum_one(&l);
            assert!(l.pane(l.active_pane()).is_some());
        }
    }
}
