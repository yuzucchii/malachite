//! Pure layout-tree logic (no GPUI). The [`Dock`](crate::Dock) is a thin view
//! over a `Layout<AnyWidget>`; persistence goes through [`TreeSnapshot`].
//!
//! Tree shape:
//! * `Node::Split` — children laid out along an [`Axis`], `sizes` are fractions
//!   (always the same length as `children`, positive, summing to 1).
//! * `Node::Tabs`  — a pane: an ordered list of items with one active item.
//!
//! Invariants maintained by every mutating operation (via [`Layout::normalize`]):
//! * no split has fewer than 2 children (single-child splits collapse),
//! * no split has a direct child split with the same axis (they are flattened),
//! * only the root pane may be empty,
//! * `active_pane` always names an existing pane, `active < items.len()` (or 0).

use serde::{Deserialize, Serialize};

mod arrange;
mod pull;

pub use arrange::{ArrangeOpts, Arrangement, LIST_FOCUS_WEIGHT, card_columns, grid_columns, row_lengths};
pub use pull::{EDGE_FRACTION, Pull};

/// Smallest fraction a split child may shrink to when no pixel-based minimum is known.
pub const DEFAULT_MIN_FRACTION: f32 = 0.05;

/// Identifies a pane (`Tabs` node). Stable for the lifetime of the pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PaneId(pub u64);

/// Identifies a `Split` node. Stable for the lifetime of the split.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SplitId(pub u64);

/// Direction children of a split are laid out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    /// Children side by side, left to right (a vertical divider between them).
    Horizontal,
    /// Children stacked top to bottom (a horizontal divider between them).
    Vertical,
}

impl Axis {
    pub fn invert(self) -> Axis {
        match self {
            Axis::Horizontal => Axis::Vertical,
            Axis::Vertical => Axis::Horizontal,
        }
    }
}

/// Where a new pane goes relative to an existing one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn axis(self) -> Axis {
        match self {
            Direction::Left | Direction::Right => Axis::Horizontal,
            Direction::Up | Direction::Down => Axis::Vertical,
        }
    }

    /// True if the new pane goes after (right of / below) the reference pane.
    pub fn is_after(self) -> bool {
        matches!(self, Direction::Right | Direction::Down)
    }
}

/// A pane: ordered items, one of them active.
#[derive(Clone, Debug)]
pub struct TabsNode<T> {
    pub id: PaneId,
    pub items: Vec<T>,
    pub active: usize,
}

impl<T> TabsNode<T> {
    pub fn active_item(&self) -> Option<&T> {
        self.items.get(self.active)
    }

    fn clamp_active(&mut self) {
        if self.items.is_empty() {
            self.active = 0;
        } else if self.active >= self.items.len() {
            self.active = self.items.len() - 1;
        }
    }
}

/// Children laid out along `axis`, sized by `sizes` (fractions summing to 1).
#[derive(Clone, Debug)]
pub struct SplitNode<T> {
    pub id: SplitId,
    pub axis: Axis,
    pub children: Vec<Node<T>>,
    pub sizes: Vec<f32>,
}

#[derive(Clone, Debug)]
pub enum Node<T> {
    Split(SplitNode<T>),
    Tabs(TabsNode<T>),
}

impl<T> Node<T> {
    fn placeholder() -> Self {
        Node::Tabs(TabsNode { id: PaneId(u64::MAX), items: Vec::new(), active: 0 })
    }

    fn collect_panes(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Tabs(t) => out.push(t.id),
            Node::Split(s) => s.children.iter().for_each(|c| c.collect_panes(out)),
        }
    }

    fn find_pane(&self, id: PaneId) -> Option<&TabsNode<T>> {
        match self {
            Node::Tabs(t) => (t.id == id).then_some(t),
            Node::Split(s) => s.children.iter().find_map(|c| c.find_pane(id)),
        }
    }

    fn find_pane_mut(&mut self, id: PaneId) -> Option<&mut TabsNode<T>> {
        match self {
            Node::Tabs(t) => (t.id == id).then_some(t),
            Node::Split(s) => s.children.iter_mut().find_map(|c| c.find_pane_mut(id)),
        }
    }

    fn find_split(&self, id: SplitId) -> Option<&SplitNode<T>> {
        match self {
            Node::Tabs(_) => None,
            Node::Split(s) if s.id == id => Some(s),
            Node::Split(s) => s.children.iter().find_map(|c| c.find_split(id)),
        }
    }

    fn find_split_mut(&mut self, id: SplitId) -> Option<&mut SplitNode<T>> {
        match self {
            Node::Tabs(_) => None,
            Node::Split(s) => {
                if s.id == id {
                    Some(s)
                } else {
                    s.children.iter_mut().find_map(|c| c.find_split_mut(id))
                }
            }
        }
    }

    fn contains_pane(&self, id: PaneId) -> bool {
        self.find_pane(id).is_some()
    }

    fn first_pane(&self) -> PaneId {
        match self {
            Node::Tabs(t) => t.id,
            Node::Split(s) => s.children[0].first_pane(),
        }
    }

    fn last_pane(&self) -> PaneId {
        match self {
            Node::Tabs(t) => t.id,
            Node::Split(s) => s.children[s.children.len() - 1].last_pane(),
        }
    }

    /// Removes the pane `id` from a split below this node. Returns the pane if found.
    /// The freed size goes to the previous sibling (or the next one if it was first).
    fn remove_pane(&mut self, id: PaneId) -> Option<TabsNode<T>> {
        let Node::Split(s) = self else { return None };
        let hit = s.children.iter().position(|c| matches!(c, Node::Tabs(t) if t.id == id));
        if let Some(ix) = hit {
            let Node::Tabs(tabs) = s.children.remove(ix) else { unreachable!() };
            let freed = s.sizes.remove(ix);
            if !s.sizes.is_empty() {
                let to = if ix > 0 { ix - 1 } else { 0 };
                s.sizes[to] += freed;
            }
            return Some(tabs);
        }
        s.children.iter_mut().find_map(|c| c.remove_pane(id))
    }
}

/// Serializable, id-free form of a layout tree. `T` is the persisted item type
/// (`WidgetSnapshot` in the dock).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", bound(deserialize = "T: Deserialize<'de>"))]
pub enum TreeSnapshot<T> {
    Split {
        axis: Axis,
        /// Fractions; repaired on load if missing/mismatched/invalid.
        #[serde(default)]
        sizes: Vec<f32>,
        children: Vec<TreeSnapshot<T>>,
    },
    Tabs {
        #[serde(default)]
        widgets: Vec<T>,
        #[serde(default)]
        active: usize,
    },
}

impl<T> TreeSnapshot<T> {
    /// A pane holding `widgets`, the first one active.
    pub fn tabs(widgets: Vec<T>) -> Self {
        TreeSnapshot::Tabs { widgets, active: 0 }
    }

    /// A split from `(size, child)` pairs; sizes are normalized on load.
    pub fn split(axis: Axis, children: Vec<(f32, TreeSnapshot<T>)>) -> Self {
        let (sizes, children) = children.into_iter().unzip();
        TreeSnapshot::Split { axis, sizes, children }
    }

    /// Converts every item, keeping the shape.
    pub fn map<U>(self, f: &mut impl FnMut(T) -> U) -> TreeSnapshot<U> {
        match self {
            TreeSnapshot::Split { axis, sizes, children } => TreeSnapshot::Split {
                axis,
                sizes,
                children: children.into_iter().map(|c| c.map(f)).collect(),
            },
            TreeSnapshot::Tabs { widgets, active } => {
                TreeSnapshot::Tabs { widgets: widgets.into_iter().map(f).collect(), active }
            }
        }
    }

    /// All items, depth first.
    pub fn items(&self) -> Vec<&T> {
        let mut out = Vec::new();
        self.collect_items(&mut out);
        out
    }

    fn collect_items<'a>(&'a self, out: &mut Vec<&'a T>) {
        match self {
            TreeSnapshot::Split { children, .. } => children.iter().for_each(|c| c.collect_items(out)),
            TreeSnapshot::Tabs { widgets, .. } => out.extend(widgets.iter()),
        }
    }
}

/// The layout tree plus the active pane and an id allocator.
#[derive(Clone, Debug)]
pub struct Layout<T> {
    root: Node<T>,
    active_pane: PaneId,
    next_id: u64,
}

impl<T> Default for Layout<T> {
    fn default() -> Self {
        Self::new()
    }
}

fn repair_sizes(sizes: &mut Vec<f32>, n: usize) {
    let valid = sizes.len() == n && sizes.iter().all(|s| s.is_finite() && *s > 0.0);
    if !valid {
        *sizes = vec![1.0 / n.max(1) as f32; n];
        return;
    }
    let sum: f32 = sizes.iter().sum();
    if (sum - 1.0).abs() > 1e-6 {
        sizes.iter_mut().for_each(|s| *s /= sum);
    }
}

impl<T> Layout<T> {
    /// A single empty pane.
    pub fn new() -> Self {
        Self {
            root: Node::Tabs(TabsNode { id: PaneId(1), items: Vec::new(), active: 0 }),
            active_pane: PaneId(1),
            next_id: 2,
        }
    }

    fn alloc(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn root(&self) -> &Node<T> {
        &self.root
    }

    pub fn active_pane(&self) -> PaneId {
        self.active_pane
    }

    /// Makes `pane` active. Returns false if it doesn't exist.
    pub fn set_active_pane(&mut self, pane: PaneId) -> bool {
        if self.root.contains_pane(pane) {
            self.active_pane = pane;
            true
        } else {
            false
        }
    }

    /// Pane ids in depth-first (visual reading) order.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.root.collect_panes(&mut out);
        out
    }

    pub fn pane(&self, id: PaneId) -> Option<&TabsNode<T>> {
        self.root.find_pane(id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut TabsNode<T>> {
        self.root.find_pane_mut(id)
    }

    pub fn split_node(&self, id: SplitId) -> Option<&SplitNode<T>> {
        self.root.find_split(id)
    }

    /// The active item of the active pane.
    pub fn active_item(&self) -> Option<&T> {
        self.pane(self.active_pane).and_then(|p| p.active_item())
    }

    /// All items with their location, depth first.
    pub fn items(&self) -> Vec<(PaneId, usize, &T)> {
        fn walk<'a, T>(n: &'a Node<T>, out: &mut Vec<(PaneId, usize, &'a T)>) {
            match n {
                Node::Tabs(t) => out.extend(t.items.iter().enumerate().map(|(i, it)| (t.id, i, it))),
                Node::Split(s) => s.children.iter().for_each(|c| walk(c, out)),
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out
    }

    pub fn item_count(&self) -> usize {
        self.items().len()
    }

    /// Location of the first item matching `pred`.
    pub fn find(&self, mut pred: impl FnMut(&T) -> bool) -> Option<(PaneId, usize)> {
        self.items().into_iter().find(|(_, _, it)| pred(it)).map(|(p, i, _)| (p, i))
    }

    /// Appends `item` to `pane` (falls back to the active pane if `pane` is gone).
    /// Returns where it went.
    pub fn add_item(&mut self, pane: PaneId, item: T, activate: bool) -> (PaneId, usize) {
        let pane = if self.root.contains_pane(pane) { pane } else { self.active_pane };
        let len = self.pane(pane).map_or(0, |p| p.items.len());
        self.insert_item(pane, len, item, activate)
    }

    /// Inserts `item` into `pane` at `index` (clamped). Falls back to the active pane.
    pub fn insert_item(&mut self, pane: PaneId, index: usize, item: T, activate: bool) -> (PaneId, usize) {
        let pane = if self.root.contains_pane(pane) { pane } else { self.active_pane };
        let tabs = self.root.find_pane_mut(pane).expect("active pane exists");
        let index = index.min(tabs.items.len());
        let was_empty = tabs.items.is_empty();
        tabs.items.insert(index, item);
        if activate || was_empty {
            tabs.active = index;
        } else if index <= tabs.active {
            tabs.active += 1;
        }
        if activate {
            self.active_pane = pane;
        }
        (pane, index)
    }

    /// Activates item `index` of `pane` and makes the pane active.
    pub fn activate_item(&mut self, pane: PaneId, index: usize) -> bool {
        match self.root.find_pane_mut(pane) {
            Some(t) if index < t.items.len() => {
                t.active = index;
                self.active_pane = pane;
                true
            }
            _ => false,
        }
    }

    /// Cycles the active item of `pane` by `delta` (wrapping).
    pub fn activate_relative(&mut self, pane: PaneId, delta: isize) -> bool {
        let Some(t) = self.root.find_pane_mut(pane) else { return false };
        if t.items.is_empty() {
            return false;
        }
        let n = t.items.len() as isize;
        t.active = ((t.active as isize + delta).rem_euclid(n)) as usize;
        true
    }

    /// Removes an item. A non-root pane left empty is closed and the tree normalized.
    pub fn remove_item(&mut self, pane: PaneId, index: usize) -> Option<T> {
        let tabs = self.root.find_pane_mut(pane)?;
        if index >= tabs.items.len() {
            return None;
        }
        let item = tabs.items.remove(index);
        if index < tabs.active || tabs.active >= tabs.items.len() {
            tabs.active = tabs.active.saturating_sub(1);
        }
        tabs.clamp_active();
        if tabs.items.is_empty() && !matches!(self.root, Node::Tabs(_)) {
            self.close_pane(pane);
        }
        Some(item)
    }

    /// Closes a pane, returning its items. Closing the root pane just empties it.
    pub fn close_pane(&mut self, pane: PaneId) -> Vec<T> {
        if let Node::Tabs(t) = &mut self.root {
            if t.id != pane {
                return Vec::new();
            }
            t.active = 0;
            return std::mem::take(&mut t.items);
        }
        let order = self.pane_ids();
        let Some(pos) = order.iter().position(|p| *p == pane) else { return Vec::new() };
        let removed = self.root.remove_pane(pane).map(|t| t.items).unwrap_or_default();
        if self.active_pane == pane {
            let next = if pos > 0 { order[pos - 1] } else { order.get(1).copied().unwrap_or(pane) };
            self.active_pane = next;
        }
        self.normalize();
        removed
    }

    /// Opens a new pane holding `item` next to `pane` in `direction`.
    /// Returns the new pane (which becomes active), or None if `pane` doesn't exist.
    pub fn split(&mut self, pane: PaneId, direction: Direction, item: T) -> Option<PaneId> {
        if !self.root.contains_pane(pane) {
            return None;
        }
        let new_id = PaneId(self.alloc());
        let split_id = SplitId(self.alloc());
        let new_tabs = Node::Tabs(TabsNode { id: new_id, items: vec![item], active: 0 });
        let axis = direction.axis();
        let after = direction.is_after();

        fn place<T>(node: &mut Node<T>, pane: PaneId, axis: Axis, after: bool, new: &mut Option<Node<T>>, split_id: SplitId) -> bool {
            match node {
                Node::Tabs(t) if t.id == pane => {
                    let old = std::mem::replace(node, Node::placeholder());
                    let new = new.take().expect("placed once");
                    let children = if after { vec![old, new] } else { vec![new, old] };
                    *node = Node::Split(SplitNode { id: split_id, axis, children, sizes: vec![0.5, 0.5] });
                    true
                }
                Node::Tabs(_) => false,
                Node::Split(s) => {
                    if s.axis == axis
                        && let Some(ix) = s.children.iter().position(|c| matches!(c, Node::Tabs(t) if t.id == pane))
                    {
                        let half = s.sizes[ix] / 2.0;
                        s.sizes[ix] = half;
                        let at = if after { ix + 1 } else { ix };
                        s.children.insert(at, new.take().expect("placed once"));
                        s.sizes.insert(at, half);
                        return true;
                    }
                    s.children.iter_mut().any(|c| place(c, pane, axis, after, new, split_id))
                }
            }
        }

        let mut new = Some(new_tabs);
        place(&mut self.root, pane, axis, after, &mut new, split_id);
        self.active_pane = new_id;
        self.normalize();
        Some(new_id)
    }

    /// Moves an item to `to` at `to_index` (clamped; index is interpreted after removal).
    /// The source pane closes if left empty (unless it is the root). The item becomes active.
    pub fn move_item(&mut self, from: PaneId, index: usize, to: PaneId, to_index: usize) -> bool {
        if !self.root.contains_pane(to) {
            return false;
        }
        if from == to {
            let Some(t) = self.root.find_pane_mut(from) else { return false };
            if index >= t.items.len() {
                return false;
            }
            let item = t.items.remove(index);
            let at = to_index.min(t.items.len());
            t.items.insert(at, item);
            t.active = at;
            self.active_pane = from;
            return true;
        }
        let Some(item) = self.take_item_keep_pane(from, index) else { return false };
        self.insert_item(to, to_index, item, true);
        self.close_if_empty(from);
        true
    }

    /// Moves an item into a new pane split off `target` in `direction`.
    /// No-op (None) if that would leave `from == target` empty.
    pub fn move_item_to_split(&mut self, from: PaneId, index: usize, target: PaneId, direction: Direction) -> Option<PaneId> {
        if !self.root.contains_pane(target) {
            return None;
        }
        let src_len = self.pane(from)?.items.len();
        if index >= src_len || (from == target && src_len == 1) {
            return None;
        }
        let item = self.take_item_keep_pane(from, index)?;
        let new = self.split(target, direction, item);
        self.close_if_empty(from);
        new
    }

    fn take_item_keep_pane(&mut self, pane: PaneId, index: usize) -> Option<T> {
        let t = self.root.find_pane_mut(pane)?;
        if index >= t.items.len() {
            return None;
        }
        let item = t.items.remove(index);
        if index < t.active || t.active >= t.items.len() {
            t.active = t.active.saturating_sub(1);
        }
        t.clamp_active();
        Some(item)
    }

    fn close_if_empty(&mut self, pane: PaneId) {
        if self.pane(pane).is_some_and(|t| t.items.is_empty()) && !matches!(self.root, Node::Tabs(_)) {
            self.close_pane(pane);
        }
    }

    /// The pane adjacent to `pane` in `direction` (nearest edge pane of the neighbor subtree).
    pub fn neighbor(&self, pane: PaneId, direction: Direction) -> Option<PaneId> {
        fn path_to<T>(n: &Node<T>, pane: PaneId, path: &mut Vec<usize>) -> bool {
            match n {
                Node::Tabs(t) => t.id == pane,
                Node::Split(s) => {
                    for (i, c) in s.children.iter().enumerate() {
                        path.push(i);
                        if path_to(c, pane, path) {
                            return true;
                        }
                        path.pop();
                    }
                    false
                }
            }
        }
        let mut path = Vec::new();
        if !path_to(&self.root, pane, &mut path) {
            return None;
        }
        // Collect the chain of ancestors.
        let mut chain: Vec<&Node<T>> = vec![&self.root];
        for &ix in &path[..path.len().saturating_sub(1)] {
            let Node::Split(s) = chain.last().unwrap() else { unreachable!() };
            chain.push(&s.children[ix]);
        }
        for depth in (0..path.len()).rev() {
            let Node::Split(s) = chain[depth] else { continue };
            if s.axis != direction.axis() {
                continue;
            }
            let ix = path[depth];
            let target = if direction.is_after() {
                (ix + 1 < s.children.len()).then(|| ix + 1)
            } else {
                ix.checked_sub(1)
            };
            if let Some(t) = target {
                let n = &s.children[t];
                return Some(if direction.is_after() { n.first_pane() } else { n.last_pane() });
            }
        }
        None
    }

    /// Moves the divider after child `handle` of `split` so it sits under `pointer` (px from
    /// the split's start, `extent` px long), keeping every child at least its minimum
    /// (`minima`, px along the split axis). See `sizing::resize`.
    pub(crate) fn drag_divider(&mut self, split: SplitId, handle: usize, extent: f32, pointer: f32, minima: &[f32]) -> bool {
        let Some(s) = self.root.find_split_mut(split) else { return false };
        crate::sizing::resize(&mut s.sizes, minima, handle, extent, pointer)
    }

    /// Moves the divider after child `handle` of `split` to `position` (a fraction of the
    /// split's full extent, 0..1), keeping both neighbors at least `min_fraction` large.
    /// Other children are untouched.
    pub fn set_split_position(&mut self, split: SplitId, handle: usize, position: f32, min_fraction: f32) -> bool {
        let Some(s) = self.root.find_split_mut(split) else { return false };
        if handle + 1 >= s.sizes.len() || !position.is_finite() {
            return false;
        }
        let start: f32 = s.sizes[..handle].iter().sum();
        let end = start + s.sizes[handle] + s.sizes[handle + 1];
        let min = min_fraction.clamp(0.0, 0.5);
        let boundary = if end - start <= 2.0 * min {
            (start + end) / 2.0
        } else {
            position.clamp(start + min, end - min)
        };
        s.sizes[handle] = boundary - start;
        s.sizes[handle + 1] = end - boundary;
        true
    }

    /// Moves the divider after child `handle` by `delta` (fraction of the split's extent).
    pub fn resize_by(&mut self, split: SplitId, handle: usize, delta: f32, min_fraction: f32) -> bool {
        let Some(s) = self.root.find_split(split) else { return false };
        if handle + 1 >= s.sizes.len() {
            return false;
        }
        let boundary: f32 = s.sizes[..=handle].iter().sum();
        self.set_split_position(split, handle, boundary + delta, min_fraction)
    }

    /// Restores the canonical shape (see module docs). Called by every mutating op.
    pub fn normalize(&mut self) {
        fn norm<T>(node: &mut Node<T>) {
            let Node::Split(s) = node else {
                if let Node::Tabs(t) = node {
                    t.clamp_active();
                }
                return;
            };
            repair_sizes(&mut s.sizes, s.children.len());
            // Normalize children, then drop empty non-root panes and flatten same-axis splits.
            let mut children = Vec::with_capacity(s.children.len());
            let mut sizes = Vec::with_capacity(s.children.len());
            for (mut child, size) in std::mem::take(&mut s.children).into_iter().zip(std::mem::take(&mut s.sizes)) {
                norm(&mut child);
                match child {
                    Node::Tabs(t) if t.items.is_empty() => {
                        // Dropped; its size is redistributed by the repair below.
                    }
                    Node::Split(inner) if inner.axis == s.axis => {
                        for (c, sz) in inner.children.into_iter().zip(inner.sizes) {
                            children.push(c);
                            sizes.push(sz * size);
                        }
                    }
                    other => {
                        children.push(other);
                        sizes.push(size);
                    }
                }
            }
            s.children = children;
            s.sizes = sizes;
            repair_sizes(&mut s.sizes, s.children.len());
            match s.children.len() {
                0 => {
                    *node = Node::Tabs(TabsNode { id: PaneId(u64::MAX), items: Vec::new(), active: 0 });
                }
                1 => {
                    let only = s.children.pop().unwrap();
                    *node = only;
                }
                _ => {}
            }
        }
        norm(&mut self.root);
        // A split collapsing to nothing leaves a placeholder id; give it a real one.
        if let Node::Tabs(t) = &mut self.root
            && t.id == PaneId(u64::MAX)
        {
            t.id = PaneId(self.next_id);
            self.next_id += 1;
        }
        if !self.root.contains_pane(self.active_pane) {
            self.active_pane = self.root.first_pane();
        }
    }

    /// Serializable form; `f` converts each item. Also returns the active pane's
    /// depth-first index.
    pub fn to_snapshot<U>(&self, mut f: impl FnMut(&T) -> U) -> (TreeSnapshot<U>, usize) {
        fn walk<T, U>(n: &Node<T>, f: &mut impl FnMut(&T) -> U) -> TreeSnapshot<U> {
            match n {
                Node::Tabs(t) => TreeSnapshot::Tabs { widgets: t.items.iter().map(&mut *f).collect(), active: t.active },
                Node::Split(s) => TreeSnapshot::Split {
                    axis: s.axis,
                    sizes: s.sizes.clone(),
                    children: s.children.iter().map(|c| walk(c, f)).collect(),
                },
            }
        }
        let active = self.pane_ids().iter().position(|p| *p == self.active_pane).unwrap_or(0);
        (walk(&self.root, &mut f), active)
    }

    /// Builds a layout from a snapshot, assigning fresh ids and repairing anything
    /// invalid (bad sizes, out-of-range active indexes, degenerate splits).
    pub fn from_snapshot(snapshot: TreeSnapshot<T>, active_pane_index: usize) -> Self {
        let mut layout = Layout { root: Node::placeholder(), active_pane: PaneId(0), next_id: 1 };
        fn build<T>(s: TreeSnapshot<T>, l: &mut Layout<T>) -> Node<T> {
            match s {
                TreeSnapshot::Tabs { widgets, active } => {
                    let mut t = TabsNode { id: PaneId(l.alloc()), items: widgets, active };
                    t.clamp_active();
                    Node::Tabs(t)
                }
                TreeSnapshot::Split { axis, sizes, children } => {
                    let id = SplitId(l.alloc());
                    let children: Vec<Node<T>> = children.into_iter().map(|c| build(c, l)).collect();
                    Node::Split(SplitNode { id, axis, children, sizes })
                }
            }
        }
        layout.root = build(snapshot, &mut layout);
        let order = layout.pane_ids();
        layout.active_pane = order.get(active_pane_index).or(order.first()).copied().unwrap_or(PaneId(0));
        layout.normalize();
        layout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tabs(l: &Layout<&'static str>, p: PaneId) -> Vec<&'static str> {
        l.pane(p).unwrap().items.clone()
    }

    fn shape(n: &Node<&'static str>) -> String {
        match n {
            Node::Tabs(t) => format!("[{}]", t.items.join(",")),
            Node::Split(s) => {
                let ax = if s.axis == Axis::Horizontal { "H" } else { "V" };
                let kids: Vec<String> = s.children.iter().map(shape).collect();
                format!("{ax}({})", kids.join(" "))
            }
        }
    }

    fn sizes_of(l: &Layout<&'static str>) -> Vec<f32> {
        match l.root() {
            Node::Split(s) => s.sizes.clone(),
            _ => vec![],
        }
    }

    fn root_split_id(l: &Layout<&'static str>) -> SplitId {
        match l.root() {
            Node::Split(s) => s.id,
            _ => panic!("root is not a split"),
        }
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    fn check_invariants(l: &Layout<&'static str>) {
        fn walk(n: &Node<&'static str>, is_root: bool) {
            match n {
                Node::Tabs(t) => {
                    assert!(is_root || !t.items.is_empty(), "non-root empty pane");
                    assert!(t.items.is_empty() && t.active == 0 || t.active < t.items.len());
                }
                Node::Split(s) => {
                    assert!(s.children.len() >= 2, "degenerate split");
                    assert_eq!(s.children.len(), s.sizes.len());
                    assert!(approx(s.sizes.iter().sum(), 1.0), "sizes sum {:?}", s.sizes);
                    for c in &s.children {
                        if let Node::Split(cs) = c {
                            assert_ne!(cs.axis, s.axis, "same-axis nesting");
                        }
                        walk(c, false);
                    }
                }
            }
        }
        walk(l.root(), true);
        assert!(l.pane(l.active_pane()).is_some());
        let ids = l.pane_ids();
        let mut dedup = ids.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(ids.len(), dedup.len(), "duplicate pane ids");
    }

    #[test]
    fn new_layout_is_single_empty_pane() {
        let l: Layout<&str> = Layout::new();
        assert_eq!(l.pane_ids().len(), 1);
        assert!(l.active_item().is_none());
        check_invariants(&l);
    }

    #[test]
    fn insert_and_activate() {
        let mut l = Layout::new();
        let p = l.active_pane();
        l.add_item(p, "a", true);
        l.add_item(p, "b", false);
        assert_eq!(l.active_item(), Some(&"a"));
        l.add_item(p, "c", true);
        assert_eq!(l.active_item(), Some(&"c"));
        assert_eq!(tabs(&l, p), vec!["a", "b", "c"]);
        // Insert before the active item keeps the same item active.
        l.insert_item(p, 0, "z", false);
        assert_eq!(l.active_item(), Some(&"c"));
        assert_eq!(tabs(&l, p), vec!["z", "a", "b", "c"]);
        assert!(l.activate_item(p, 1));
        assert_eq!(l.active_item(), Some(&"a"));
        assert!(!l.activate_item(p, 99));
        assert!(l.activate_relative(p, -2));
        assert_eq!(l.active_item(), Some(&"c"));
        assert!(l.activate_relative(p, 1));
        assert_eq!(l.active_item(), Some(&"z"));
        // Unknown pane falls back to the active pane.
        let (pp, ix) = l.add_item(PaneId(999), "q", false);
        assert_eq!((pp, ix), (p, 4));
        check_invariants(&l);
    }

    #[test]
    fn split_creates_and_flattens() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        assert_eq!(shape(l.root()), "H([a] [b])");
        assert_eq!(l.active_pane(), b);
        assert_eq!(sizes_of(&l), vec![0.5, 0.5]);
        // Same axis: becomes a sibling, halving b.
        let c = l.split(b, Direction::Right, "c").unwrap();
        assert_eq!(shape(l.root()), "H([a] [b] [c])");
        assert_eq!(sizes_of(&l), vec![0.5, 0.25, 0.25]);
        // Left of a.
        l.split(a, Direction::Left, "z").unwrap();
        assert_eq!(shape(l.root()), "H([z] [a] [b] [c])");
        // Cross axis: nested split.
        l.split(c, Direction::Down, "d").unwrap();
        assert_eq!(shape(l.root()), "H([z] [a] [b] V([c] [d]))");
        l.split(c, Direction::Up, "u").unwrap();
        assert_eq!(shape(l.root()), "H([z] [a] [b] V([u] [c] [d]))");
        check_invariants(&l);
        assert!(l.split(PaneId(12345), Direction::Up, "x").is_none());
    }

    #[test]
    fn remove_item_closes_empty_pane_and_collapses() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        let c = l.split(b, Direction::Down, "c").unwrap();
        assert_eq!(shape(l.root()), "H([a] V([b] [c]))");
        assert_eq!(l.remove_item(c, 0), Some("c"));
        // V split collapsed into its only child.
        assert_eq!(shape(l.root()), "H([a] [b])");
        assert!(l.pane(c).is_none());
        assert_eq!(l.active_pane(), b, "active falls back to previous pane");
        assert_eq!(l.remove_item(b, 0), Some("b"));
        assert_eq!(shape(l.root()), "[a]");
        // Root pane is never removed; it just empties.
        assert_eq!(l.remove_item(a, 0), Some("a"));
        assert_eq!(shape(l.root()), "[]");
        assert_eq!(l.pane_ids(), vec![a]);
        assert_eq!(l.remove_item(a, 0), None);
        check_invariants(&l);
    }

    #[test]
    fn remove_item_adjusts_active() {
        let mut l = Layout::new();
        let p = l.active_pane();
        for x in ["a", "b", "c", "d"] {
            l.add_item(p, x, false);
        }
        l.activate_item(p, 2); // c
        l.remove_item(p, 0); // before active
        assert_eq!(l.active_item(), Some(&"c"));
        l.remove_item(p, 1); // the active one (c) -> the tab that slid into its place
        assert_eq!(l.active_item(), Some(&"d"));
        l.remove_item(p, 1); // d was last -> previous tab
        assert_eq!(l.pane(p).unwrap().active, 0);
        assert_eq!(l.active_item(), Some(&"b"));
        check_invariants(&l);
    }

    #[test]
    fn close_pane_returns_items_and_redistributes_size() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        l.add_item(b, "b2", false);
        let c = l.split(b, Direction::Right, "c").unwrap();
        assert_eq!(sizes_of(&l), vec![0.5, 0.25, 0.25]);
        assert_eq!(l.close_pane(b), vec!["b", "b2"]);
        assert_eq!(shape(l.root()), "H([a] [c])");
        assert_eq!(sizes_of(&l), vec![0.75, 0.25]);
        assert_eq!(l.active_pane(), c);
        l.close_pane(a);
        assert_eq!(shape(l.root()), "[c]");
        assert_eq!(l.active_pane(), c);
        assert_eq!(l.close_pane(PaneId(4242)), Vec::<&str>::new());
        assert_eq!(l.close_pane(c), vec!["c"]);
        assert_eq!(shape(l.root()), "[]");
        check_invariants(&l);
    }

    #[test]
    fn collapse_flattens_same_axis_after_middle_removal() {
        // H(a, V(b, H(c, d)))  — removing b leaves V(H(c,d)) -> H(c,d) -> flattened into root H.
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        let c = l.split(b, Direction::Down, "c").unwrap();
        l.split(c, Direction::Right, "d").unwrap();
        assert_eq!(shape(l.root()), "H([a] V([b] H([c] [d])))");
        l.remove_item(b, 0);
        assert_eq!(shape(l.root()), "H([a] [c] [d])");
        let s = sizes_of(&l);
        assert!(approx(s[0], 0.5) && approx(s[1], 0.25) && approx(s[2], 0.25), "{s:?}");
        check_invariants(&l);
    }

    #[test]
    fn move_item_between_and_within_panes() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a1", true);
        l.add_item(a, "a2", false);
        l.add_item(a, "a3", false);
        let b = l.split(a, Direction::Right, "b1").unwrap();
        // Reorder within a pane.
        assert!(l.move_item(a, 0, a, 2));
        assert_eq!(tabs(&l, a), vec!["a2", "a3", "a1"]);
        assert_eq!(l.pane(a).unwrap().active, 2);
        // Move across panes.
        assert!(l.move_item(a, 0, b, 0));
        assert_eq!(tabs(&l, b), vec!["a2", "b1"]);
        assert_eq!(l.active_pane(), b);
        assert_eq!(l.active_item(), Some(&"a2"));
        // Moving the last item out closes the source pane.
        assert!(l.move_item(b, 1, a, 99));
        assert!(l.move_item(b, 0, a, 0));
        assert!(l.pane(b).is_none());
        assert_eq!(shape(l.root()), "[a2,a3,a1,b1]");
        assert!(!l.move_item(a, 10, a, 0));
        assert!(!l.move_item(a, 0, PaneId(777), 0));
        check_invariants(&l);
    }

    #[test]
    fn move_item_to_split() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        // Can't split a pane's only item off itself.
        assert!(l.move_item_to_split(a, 0, a, Direction::Right).is_none());
        assert_eq!(shape(l.root()), "[a]");
        l.add_item(a, "b", true);
        let nb = l.move_item_to_split(a, 1, a, Direction::Down).unwrap();
        assert_eq!(shape(l.root()), "V([a] [b])");
        assert_eq!(l.active_pane(), nb);
        // Moving the only item of nb next to a: nb closes, new pane appears left of a.
        let nn = l.move_item_to_split(nb, 0, a, Direction::Left).unwrap();
        assert_eq!(shape(l.root()), "H([b] [a])");
        assert_eq!(l.active_pane(), nn);
        assert!(l.pane(nb).is_none());
        check_invariants(&l);
    }

    #[test]
    fn neighbor_navigation() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        let c = l.split(b, Direction::Down, "c").unwrap();
        // H([a] V([b] [c]))
        assert_eq!(l.neighbor(a, Direction::Right), Some(b));
        assert_eq!(l.neighbor(c, Direction::Left), Some(a));
        assert_eq!(l.neighbor(b, Direction::Down), Some(c));
        assert_eq!(l.neighbor(c, Direction::Up), Some(b));
        assert_eq!(l.neighbor(a, Direction::Left), None);
        assert_eq!(l.neighbor(a, Direction::Up), None);
        assert_eq!(l.neighbor(b, Direction::Right), None);
    }

    #[test]
    fn resize_clamps_and_preserves_other_children() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "a", true);
        let b = l.split(a, Direction::Right, "b").unwrap();
        l.split(b, Direction::Right, "c").unwrap();
        let sid = root_split_id(&l);
        // sizes [0.5, 0.25, 0.25]; move divider 0 to 0.3.
        assert!(l.set_split_position(sid, 0, 0.3, 0.1));
        let s = sizes_of(&l);
        assert!(approx(s[0], 0.3) && approx(s[1], 0.45) && approx(s[2], 0.25), "{s:?}");
        // Drag far right: clamped so child 1 keeps min 0.1; child 2 untouched.
        assert!(l.set_split_position(sid, 0, 2.0, 0.1));
        let s = sizes_of(&l);
        assert!(approx(s[0], 0.65) && approx(s[1], 0.1) && approx(s[2], 0.25), "{s:?}");
        // Drag far left: clamped at min.
        assert!(l.set_split_position(sid, 0, -1.0, 0.1));
        let s = sizes_of(&l);
        assert!(approx(s[0], 0.1) && approx(s[1], 0.65), "{s:?}");
        // Relative resize.
        assert!(l.resize_by(sid, 1, 0.1, 0.1));
        let s = sizes_of(&l);
        assert!(approx(s[1], 0.75) && approx(s[2], 0.15), "{s:?}");
        // Min fraction larger than the pair: snaps to the midpoint.
        assert!(l.set_split_position(sid, 1, 0.0, 0.49));
        let s = sizes_of(&l);
        assert!(approx(s[1], 0.45) && approx(s[2], 0.45), "{s:?}");
        assert!(approx(s.iter().sum(), 1.0));
        // Invalid handle / split / NaN.
        assert!(!l.set_split_position(sid, 2, 0.5, 0.1));
        assert!(!l.set_split_position(SplitId(9999), 0, 0.5, 0.1));
        assert!(!l.set_split_position(sid, 0, f32::NAN, 0.1));
        check_invariants(&l);
    }

    #[test]
    fn snapshot_round_trip_through_json() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "sidebar", true);
        let b = l.split(a, Direction::Right, "chat").unwrap();
        let c = l.split(b, Direction::Right, "agents").unwrap();
        l.add_item(c, "diff", false);
        l.add_item(c, "symbols", false);
        l.activate_item(c, 1);
        l.split(c, Direction::Down, "log").unwrap();
        let sid = root_split_id(&l);
        l.set_split_position(sid, 0, 0.2, 0.05);
        l.set_active_pane(b);

        let (snap, active) = l.to_snapshot(|s| s.to_string());
        let json = serde_json::to_string(&(snap.clone(), active)).unwrap();
        let (back, back_active): (TreeSnapshot<String>, usize) = serde_json::from_str(&json).unwrap();
        assert_eq!(back, snap);
        let restored: Layout<String> = Layout::from_snapshot(back, back_active);
        let (snap2, active2) = restored.to_snapshot(|s| s.clone());
        assert_eq!(snap2, snap);
        assert_eq!(active2, active);
        assert_eq!(restored.active_item().map(String::as_str), Some("chat"));
        let p = restored.pane_ids();
        assert_eq!(restored.pane(p[2]).unwrap().active, 1);
        assert_eq!(snap.items().len(), 6);
    }

    #[test]
    fn snapshot_json_shape_is_readable() {
        let snap: TreeSnapshot<String> = TreeSnapshot::split(
            Axis::Horizontal,
            vec![(1.0, TreeSnapshot::tabs(vec!["a".into()])), (3.0, TreeSnapshot::tabs(vec!["b".into()]))],
        );
        let v = serde_json::to_value(&snap).unwrap();
        assert_eq!(v["type"], "split");
        assert_eq!(v["axis"], "horizontal");
        assert_eq!(v["children"][1]["type"], "tabs");
        assert_eq!(v["children"][1]["widgets"][0], "b");
        let l: Layout<String> = Layout::from_snapshot(snap, 0);
        let Node::Split(s) = l.root() else { panic!() };
        assert!(approx(s.sizes[0], 0.25) && approx(s.sizes[1], 0.75));
    }

    #[test]
    fn from_snapshot_repairs_garbage() {
        // Bad sizes, out-of-range active, single-child split, nested same axis, empty panes,
        // out-of-range active pane index.
        let json = r#"{"type":"split","axis":"vertical","sizes":[-1, 2],"children":[
            {"type":"split","axis":"horizontal","children":[{"type":"tabs","widgets":["a"],"active":7}]},
            {"type":"split","axis":"vertical","sizes":[1,1],"children":[
                {"type":"tabs","widgets":["b"]},{"type":"tabs","widgets":[]}, {"type":"tabs","widgets":["c"]}]}
        ]}"#;
        let snap: TreeSnapshot<String> = serde_json::from_str(json).unwrap();
        let l = Layout::from_snapshot(snap, 99);
        let (out, _) = l.to_snapshot(|s| s.clone());
        let expected = TreeSnapshot::Split {
            axis: Axis::Vertical,
            sizes: vec![0.5, 0.25, 0.25],
            children: vec![
                TreeSnapshot::Tabs { widgets: vec!["a".to_string()], active: 0 },
                TreeSnapshot::Tabs { widgets: vec!["b".to_string()], active: 0 },
                TreeSnapshot::Tabs { widgets: vec!["c".to_string()], active: 0 },
            ],
        };
        assert_eq!(out, expected);
        assert!(l.pane(l.active_pane()).is_some());

        // A split with no children becomes an empty root pane.
        let empty: TreeSnapshot<String> = serde_json::from_str(r#"{"type":"split","axis":"horizontal","children":[]}"#).unwrap();
        let l = Layout::from_snapshot(empty, 0);
        assert!(matches!(l.root(), Node::Tabs(t) if t.items.is_empty()));
        assert!(l.pane(l.active_pane()).is_some());
    }

    #[test]
    fn find_and_items() {
        let mut l = Layout::new();
        let a = l.active_pane();
        l.add_item(a, "x", true);
        let b = l.split(a, Direction::Down, "y").unwrap();
        l.add_item(b, "z", false);
        assert_eq!(l.find(|s| *s == "z"), Some((b, 1)));
        assert_eq!(l.find(|s| *s == "nope"), None);
        assert_eq!(l.item_count(), 3);
        let all: Vec<_> = l.items().into_iter().map(|(_, _, s)| *s).collect();
        assert_eq!(all, vec!["x", "y", "z"]);
    }

    #[test]
    fn many_random_ops_keep_invariants() {
        // Deterministic pseudo-random op sequence.
        let mut seed: u64 = 0x9e3779b97f4a7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let dirs = [Direction::Left, Direction::Right, Direction::Up, Direction::Down];
        let mut l: Layout<&'static str> = Layout::new();
        for step in 0..2000 {
            let panes = l.pane_ids();
            let p = panes[(next() as usize) % panes.len()];
            let len = l.pane(p).unwrap().items.len();
            let name = names[step % names.len()];
            match next() % 7 {
                0 | 1 => {
                    l.add_item(p, name, next() % 2 == 0);
                }
                2 => {
                    l.split(p, dirs[(next() % 4) as usize], name);
                }
                3 if len > 0 => {
                    l.remove_item(p, (next() as usize) % len);
                }
                4 if len > 0 => {
                    let q = panes[(next() as usize) % panes.len()];
                    l.move_item(p, (next() as usize) % len, q, next() as usize % 4);
                }
                5 if len > 0 => {
                    let q = panes[(next() as usize) % panes.len()];
                    l.move_item_to_split(p, (next() as usize) % len, q, dirs[(next() % 4) as usize]);
                }
                6 => {
                    if let Node::Split(s) = l.root() {
                        let id = s.id;
                        let h = (next() as usize) % (s.children.len() - 1);
                        l.set_split_position(id, h, (next() % 100) as f32 / 100.0, 0.05);
                    }
                }
                _ => {
                    if next() % 5 == 0 {
                        l.close_pane(p);
                    }
                }
            }
            check_invariants(&l);
            if step % 100 == 0 {
                let (s, a) = l.to_snapshot(|x| *x);
                let r = Layout::from_snapshot(s.clone(), a);
                check_invariants(&r);
                assert_eq!(r.to_snapshot(|x| *x).0, s);
            }
        }
    }
}
