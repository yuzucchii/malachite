//! Pane-order operations on a layout tree: swapping two panes and equalizing a split. They
//! permute the contents of the existing slots, so the shape and sizes of the tree stay.
//! (The whole-dock Tiles/Grid/List/Cards arrangement modes were removed: where new widgets
//! land is a placement style, see `place.rs`.)

use std::collections::HashMap;

use super::{Layout, Node, PaneId, SplitId, TabsNode};

fn empty_pane<T>() -> TabsNode<T> {
    TabsNode { id: PaneId(u64::MAX), items: Vec::new(), active: 0 }
}

impl<T> Layout<T> {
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
    use crate::layout::{Axis, TreeSnapshot};

    type L = Layout<&'static str>;

    fn leaf(items: &[&'static str]) -> TreeSnapshot<&'static str> {
        TreeSnapshot::tabs(items.to_vec())
    }

    fn sample() -> L {
        Layout::from_snapshot(
            TreeSnapshot::split(
                Axis::Horizontal,
                vec![
                    (0.2, leaf(&["side"])),
                    (0.5, TreeSnapshot::split(Axis::Vertical, vec![(0.7, leaf(&["chat"])), (0.3, leaf(&["term"]))])),
                    (0.3, leaf(&["agents", "diff", "symbols"])),
                ],
            ),
            0,
        )
    }

    #[test]
    fn swap_exchanges_panes_and_keeps_the_slots() {
        let mut l = sample();
        let ids = l.pane_ids();
        let sizes = |l: &L| match l.root() {
            Node::Split(s) => s.sizes.clone(),
            _ => vec![],
        };
        let slots = sizes(&l);
        assert!(l.swap_panes(ids[0], ids[3]));
        assert_eq!(l.pane_ids(), vec![ids[3], ids[1], ids[2], ids[0]]);
        assert_eq!(sizes(&l), slots);
        assert!(!l.swap_panes(ids[1], ids[1]));
        assert!(!l.swap_panes(ids[1], PaneId(999)));
        assert_eq!(l.item_count(), 6);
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
