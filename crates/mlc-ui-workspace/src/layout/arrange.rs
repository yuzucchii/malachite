//! Arrangement modes: pure conversions of a layout tree into a tidy shape.
//!
//! * `Tiles`: the free tree (what the person built by splitting and dragging dividers).
//! * `Grid`: panes in equal cells, rows balanced, columns picked from the window's aspect.
//! * `List`: one column; the focused pane is taller.
//! * `Cards`: like the grid, but the column count follows a minimum card width, so a wide
//!   window gets more cards per row and a narrow one wraps.
//!
//! Every conversion keeps each pane (its id, its tab group, its active tab) and the
//! depth-first reading order; only the nesting and the sizes are rebuilt. Nothing is lost,
//! nothing is duplicated. The pane-order operations (`swap_panes`, `reorder_pane`) permute
//! the contents of the existing slots, so the shape and sizes of the arrangement stay.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::{Axis, Direction, Layout, Node, PaneId, SplitId, SplitNode, TabsNode};

/// How the dock arranges its panes. Saved with the layout; a missing value is `Tiles`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arrangement {
    Grid,
    List,
    Cards,
    /// The free tree. Also what an unknown saved value loads as (serde needs `other` last), so
    /// a layout written by a newer build with another mode still opens.
    #[default]
    #[serde(other)]
    Tiles,
}

impl Arrangement {
    pub const ALL: [Arrangement; 4] = [Arrangement::Tiles, Arrangement::Grid, Arrangement::List, Arrangement::Cards];

    pub fn label(self) -> &'static str {
        match self {
            Arrangement::Tiles => "Tiles",
            Arrangement::Grid => "Grid",
            Arrangement::List => "List",
            Arrangement::Cards => "Cards",
        }
    }

    /// Whether the tree is kept tidy by the dock (panes are reordered, never nested by hand).
    pub fn is_flat(self) -> bool {
        self != Arrangement::Tiles
    }
}

/// Inputs of a conversion, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrangeOpts {
    /// The space the panes share (the dock's viewport).
    pub area: (f32, f32),
    /// Narrowest a card may get before the row wraps.
    pub card_min_width: f32,
}

impl Default for ArrangeOpts {
    fn default() -> Self {
        Self { area: (1200., 800.), card_min_width: 320. }
    }
}

/// The focused row of a list takes this many shares against one for the others.
pub const LIST_FOCUS_WEIGHT: f32 = 1.6;

/// Columns of a grid of `n` equal cells in an area of the given aspect (width / height):
/// the count whose cells are closest to a 4:3 box.
pub fn grid_columns(n: usize, aspect: f32) -> usize {
    if n <= 1 {
        return 1;
    }
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 1.5 };
    let cols = ((n as f32 * aspect / (4.0 / 3.0)).sqrt().round() as usize).clamp(1, n);
    // Fewer, fuller rows beat a ragged last row: use as few columns as the row count needs.
    let rows = n.div_ceil(cols);
    n.div_ceil(rows)
}

/// Columns of a card wall: as many as fit at `card_min_width`, at least one, at most `n`.
pub fn card_columns(n: usize, width: f32, card_min_width: f32, gap: f32) -> usize {
    if n <= 1 {
        return 1;
    }
    let fit = if width.is_finite() && card_min_width > 0.0 { ((width + gap) / (card_min_width + gap)).floor() as usize } else { 1 };
    let cols = fit.clamp(1, n);
    let rows = n.div_ceil(cols);
    n.div_ceil(rows)
}

/// Row lengths for `n` items in `cols` columns: balanced (they differ by at most one), longer
/// rows first, summing to `n`.
pub fn row_lengths(n: usize, cols: usize) -> Vec<usize> {
    if n == 0 {
        return Vec::new();
    }
    let rows = n.div_ceil(cols.max(1));
    let (base, extra) = (n / rows, n % rows);
    (0..rows).map(|r| base + usize::from(r < extra)).collect()
}

fn normalized(weights: &[f32]) -> Vec<f32> {
    let sum: f32 = weights.iter().sum();
    weights.iter().map(|w| w / sum).collect()
}

fn empty_pane<T>() -> TabsNode<T> {
    TabsNode { id: PaneId(u64::MAX), items: Vec::new(), active: 0 }
}

impl<T> Layout<T> {
    fn drain_panes(node: Node<T>, out: &mut Vec<TabsNode<T>>) {
        match node {
            Node::Tabs(t) => out.push(t),
            Node::Split(s) => s.children.into_iter().for_each(|c| Self::drain_panes(c, out)),
        }
    }

    /// Rebuilds the tree in `mode` from the panes in reading order. `Tiles` leaves the tree as
    /// it is. Returns whether the tree was rebuilt (false: fewer than two panes, or `Tiles`).
    /// The active pane stays active; the focused pane of a list gets the taller row.
    pub fn arrange(&mut self, mode: Arrangement, opts: ArrangeOpts) -> bool {
        const GAP: f32 = 5.;
        if mode == Arrangement::Tiles {
            return false;
        }
        let n = self.pane_ids().len();
        if n < 2 {
            return false;
        }
        let (w, h) = opts.area;
        let rows = match mode {
            Arrangement::Tiles => unreachable!("handled above"),
            Arrangement::List => vec![1; n],
            Arrangement::Grid => row_lengths(n, grid_columns(n, if h > 0.0 { w / h } else { 1.5 })),
            Arrangement::Cards => row_lengths(n, card_columns(n, w, opts.card_min_width, GAP)),
        };
        let focus = self.active_pane;
        let old = std::mem::replace(&mut self.root, Node::placeholder());
        let mut panes = Vec::with_capacity(n);
        Self::drain_panes(old, &mut panes);

        let mut iter = panes.into_iter();
        let mut row_nodes = Vec::with_capacity(rows.len());
        let mut row_weights = Vec::with_capacity(rows.len());
        for len in rows {
            let cells: Vec<TabsNode<T>> = iter.by_ref().take(len).collect();
            // A list gives the focused row more height; grids and cards are equal.
            row_weights.push(if mode == Arrangement::List && cells.iter().any(|c| c.id == focus) { LIST_FOCUS_WEIGHT } else { 1.0 });
            row_nodes.push(if cells.len() == 1 {
                Node::Tabs(cells.into_iter().next().expect("one cell"))
            } else {
                let sizes = vec![1.0 / cells.len() as f32; cells.len()];
                let id = SplitId(self.alloc());
                Node::Split(SplitNode { id, axis: Axis::Horizontal, children: cells.into_iter().map(Node::Tabs).collect(), sizes })
            });
        }
        self.root = if row_nodes.len() == 1 {
            row_nodes.pop().expect("one row")
        } else {
            let id = SplitId(self.alloc());
            Node::Split(SplitNode { id, axis: Axis::Vertical, children: row_nodes, sizes: normalized(&row_weights) })
        };
        self.normalize();
        true
    }

    /// Gives the contents of the pane slots a new order: `order` is the new reading order and
    /// must hold exactly the current pane ids. Slots (shape, sizes) stay; panes (id, tabs) move.
    fn permute_panes(&mut self, order: &[PaneId]) -> bool {
        fn slots<'a, T>(node: &'a mut Node<T>, out: &mut Vec<&'a mut TabsNode<T>>) {
            match node {
                Node::Tabs(t) => out.push(t),
                Node::Split(s) => s.children.iter_mut().for_each(|c| slots(c, out)),
            }
        }
        let current = self.pane_ids();
        if current == order {
            return false;
        }
        let mut sorted = current.clone();
        sorted.sort();
        let mut wanted = order.to_vec();
        wanted.sort();
        if sorted != wanted {
            return false;
        }
        let mut places = Vec::new();
        slots(&mut self.root, &mut places);
        let mut taken: HashMap<PaneId, TabsNode<T>> =
            places.iter_mut().map(|p| (p.id, std::mem::replace(&mut **p, empty_pane()))).collect();
        for (place, id) in places.into_iter().zip(order) {
            *place = taken.remove(id).expect("same set of ids");
        }
        true
    }

    /// Exchanges two panes (tab groups) in their slots; the slots keep their sizes.
    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) -> bool {
        let mut order = self.pane_ids();
        let (Some(i), Some(j)) = (order.iter().position(|p| *p == a), order.iter().position(|p| *p == b)) else { return false };
        if i == j {
            return false;
        }
        order.swap(i, j);
        self.permute_panes(&order)
    }

    /// Moves `pane` before (or after) `target` in the reading order, shifting the panes in
    /// between: the reorder of a list, a grid or a wall of cards.
    pub fn reorder_pane(&mut self, pane: PaneId, target: PaneId, after: bool) -> bool {
        if pane == target {
            return false;
        }
        let mut order = self.pane_ids();
        let Some(from) = order.iter().position(|p| *p == pane) else { return false };
        if !order.contains(&target) {
            return false;
        }
        order.remove(from);
        let at = order.iter().position(|p| *p == target).expect("target stays") + usize::from(after);
        order.insert(at, pane);
        self.permute_panes(&order)
    }

    /// Swaps `pane` with its neighbour in `direction` (the arrows of a flat arrangement).
    pub fn swap_with_neighbor(&mut self, pane: PaneId, direction: Direction) -> bool {
        match self.neighbor(pane, direction) {
            Some(n) => self.swap_panes(pane, n),
            None => false,
        }
    }

    /// Makes every child of `split` equally large (double-click on a divider).
    pub fn equalize_split(&mut self, split: SplitId) -> bool {
        let Some(s) = self.root.find_split_mut(split) else { return false };
        let equal = 1.0 / s.children.len() as f32;
        if s.sizes.iter().all(|x| (x - equal).abs() < 1e-6) {
            return false;
        }
        s.sizes.iter_mut().for_each(|x| *x = equal);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::TreeSnapshot;

    type L = Layout<&'static str>;

    fn tree(spec: TreeSnapshot<&'static str>) -> L {
        Layout::from_snapshot(spec, 0)
    }

    fn leaf(items: &[&'static str]) -> TreeSnapshot<&'static str> {
        TreeSnapshot::tabs(items.to_vec())
    }

    /// Chat beside a column of two panes, the right one with three tabs.
    fn sample() -> L {
        tree(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.2, leaf(&["side"])),
                (0.5, TreeSnapshot::split(Axis::Vertical, vec![(0.7, leaf(&["chat"])), (0.3, leaf(&["term"]))])),
                (0.3, leaf(&["agents", "diff", "symbols"])),
            ],
        ))
    }

    fn contents(l: &L) -> Vec<(PaneId, Vec<&'static str>, usize)> {
        l.pane_ids().into_iter().map(|p| (p, l.pane(p).unwrap().items.clone(), l.pane(p).unwrap().active)).collect()
    }

    fn grid_shape(l: &L) -> Vec<usize> {
        match l.root() {
            Node::Tabs(_) => vec![1],
            Node::Split(s) if s.axis == Axis::Horizontal => vec![s.children.len()],
            Node::Split(s) => s
                .children
                .iter()
                .map(|c| match c {
                    Node::Split(r) => r.children.len(),
                    Node::Tabs(_) => 1,
                })
                .collect(),
        }
    }

    fn assert_valid(l: &L) {
        fn walk(n: &Node<&'static str>, root: bool) {
            match n {
                Node::Tabs(t) => assert!(root || !t.items.is_empty()),
                Node::Split(s) => {
                    assert!(s.children.len() >= 2);
                    assert_eq!(s.children.len(), s.sizes.len());
                    assert!((s.sizes.iter().sum::<f32>() - 1.0).abs() < 1e-4, "{:?}", s.sizes);
                    for c in &s.children {
                        if let Node::Split(cs) = c {
                            assert_ne!(cs.axis, s.axis);
                        }
                        walk(c, false);
                    }
                }
            }
        }
        walk(l.root(), true);
        assert!(l.pane(l.active_pane()).is_some());
    }

    #[test]
    fn shapes_are_balanced() {
        assert_eq!(row_lengths(5, 2), vec![2, 2, 1]);
        assert_eq!(row_lengths(7, 3), vec![3, 2, 2]);
        assert_eq!(row_lengths(4, 4), vec![4]);
        assert_eq!(row_lengths(0, 3), Vec::<usize>::new());
        for n in 1..40 {
            for cols in 1..9 {
                let rows = row_lengths(n, cols);
                assert_eq!(rows.iter().sum::<usize>(), n);
                assert!(rows.iter().all(|r| *r >= 1 && *r <= cols));
                assert!(rows.iter().max().unwrap() - rows.iter().min().unwrap() <= 1);
            }
        }
        assert_eq!(grid_columns(1, 1.7), 1);
        assert_eq!(grid_columns(4, 1.0), 2);
        assert!(grid_columns(6, 2.5) >= grid_columns(6, 0.6));
        assert_eq!(card_columns(5, 1000., 320., 5.), 3);
        assert_eq!(card_columns(2, 3000., 320., 5.), 2);
        assert_eq!(card_columns(9, 100., 320., 5.), 1);
        assert_eq!(card_columns(3, f32::NAN, 320., 5.), 1);
    }

    #[test]
    fn every_mode_keeps_every_pane_and_the_reading_order() {
        for mode in Arrangement::ALL {
            let mut l = sample();
            let before = contents(&l);
            l.arrange(mode, ArrangeOpts::default());
            assert_valid(&l);
            assert_eq!(contents(&l), before, "{mode:?} must keep panes, tab groups, active tabs and order");
        }
    }

    #[test]
    fn list_is_one_column_with_the_focused_row_taller() {
        let mut l = sample();
        let focus = l.pane_ids()[1];
        l.set_active_pane(focus);
        l.arrange(Arrangement::List, ArrangeOpts::default());
        let Node::Split(s) = l.root() else { panic!("a list is a split") };
        assert_eq!(s.axis, Axis::Vertical);
        assert_eq!(s.children.len(), 4);
        assert!(s.sizes[1] > s.sizes[0] && (s.sizes[0] - s.sizes[2]).abs() < 1e-6);
        assert_eq!(l.active_pane(), focus);
    }

    #[test]
    fn grid_and_cards_differ_by_columns() {
        let mut wide = sample();
        wide.arrange(Arrangement::Cards, ArrangeOpts { area: (1700., 900.), card_min_width: 320. });
        assert_eq!(grid_shape(&wide), vec![4], "a wide window lays four cards in one row");
        let mut narrow = sample();
        narrow.arrange(Arrangement::Cards, ArrangeOpts { area: (700., 900.), card_min_width: 320. });
        assert_eq!(grid_shape(&narrow), vec![2, 2]);
        let mut grid = sample();
        grid.arrange(Arrangement::Grid, ArrangeOpts { area: (1000., 1000.), card_min_width: 320. });
        assert_eq!(grid_shape(&grid), vec![2, 2]);
        // Equal cells.
        let Node::Split(s) = grid.root() else { panic!() };
        assert!(s.sizes.iter().all(|x| (x - 0.5).abs() < 1e-6));
    }

    #[test]
    fn tiles_and_single_panes_are_left_alone() {
        let mut l = sample();
        let sizes = format!("{:?}", l.to_snapshot(|t| *t).0);
        assert!(!l.arrange(Arrangement::Tiles, ArrangeOpts::default()));
        assert_eq!(format!("{:?}", l.to_snapshot(|t| *t).0), sizes);
        let mut one = tree(leaf(&["a", "b"]));
        assert!(!one.arrange(Arrangement::Grid, ArrangeOpts::default()));
        let mut empty: L = Layout::new();
        assert!(!empty.arrange(Arrangement::List, ArrangeOpts::default()));
    }

    #[test]
    fn round_trips_through_every_mode_lose_nothing() {
        let mut l = sample();
        let before = contents(&l);
        let items: Vec<_> = {
            let mut v: Vec<_> = l.items().into_iter().map(|(_, _, i)| *i).collect();
            v.sort();
            v
        };
        for mode in [Arrangement::Grid, Arrangement::List, Arrangement::Cards, Arrangement::Grid, Arrangement::Tiles, Arrangement::List] {
            l.arrange(mode, ArrangeOpts::default());
            assert_valid(&l);
            let mut now: Vec<_> = l.items().into_iter().map(|(_, _, i)| *i).collect();
            now.sort();
            assert_eq!(now, items);
        }
        assert_eq!(contents(&l), before);
        // A snapshot of any arrangement loads back to the same panes.
        let (snap, active) = l.to_snapshot(|t| *t);
        let back = Layout::from_snapshot(snap, active);
        assert_eq!(back.pane_ids().len(), l.pane_ids().len());
        assert_eq!(back.item_count(), l.item_count());
    }

    #[test]
    fn reorder_moves_a_pane_and_keeps_the_slots() {
        let mut l = sample();
        l.arrange(Arrangement::List, ArrangeOpts::default());
        let ids = l.pane_ids();
        let sizes = |l: &L| match l.root() {
            Node::Split(s) => s.sizes.clone(),
            _ => vec![],
        };
        let slots = sizes(&l);
        // Last pane to the front.
        assert!(l.reorder_pane(ids[3], ids[0], false));
        assert_eq!(l.pane_ids(), vec![ids[3], ids[0], ids[1], ids[2]]);
        assert_eq!(sizes(&l), slots);
        // After a target.
        assert!(l.reorder_pane(ids[3], ids[2], true));
        assert_eq!(l.pane_ids(), vec![ids[0], ids[1], ids[2], ids[3]]);
        // No-ops.
        assert!(!l.reorder_pane(ids[1], ids[1], true));
        assert!(!l.reorder_pane(ids[1], ids[0], true), "already right after it");
        assert!(!l.reorder_pane(PaneId(999), ids[0], true));
        assert!(!l.reorder_pane(ids[0], PaneId(999), true));
        // Swap and neighbour swap.
        assert!(l.swap_panes(ids[0], ids[3]));
        assert_eq!(l.pane_ids(), vec![ids[3], ids[1], ids[2], ids[0]]);
        assert!(l.swap_with_neighbor(ids[0], Direction::Up));
        assert_eq!(l.pane_ids(), vec![ids[3], ids[1], ids[0], ids[2]]);
        assert!(!l.swap_with_neighbor(ids[3], Direction::Up), "nothing above the first row");
        assert!(!l.swap_with_neighbor(ids[3], Direction::Left), "a list has no columns");
        assert_valid(&l);
        let kept: Vec<_> = contents(&l).into_iter().map(|(_, items, _)| items.len()).collect();
        assert_eq!(kept.iter().sum::<usize>(), 6);
    }

    #[test]
    fn equalize_split_sets_equal_sizes() {
        let mut l = sample();
        let Node::Split(root) = l.root() else { panic!() };
        let id = root.id;
        assert!(l.equalize_split(id));
        let Node::Split(root) = l.root() else { panic!() };
        assert!(root.sizes.iter().all(|s| (s - 1.0 / 3.0).abs() < 1e-6));
        assert!(!l.equalize_split(id), "already equal");
        assert!(!l.equalize_split(SplitId(9999)));
    }
}
