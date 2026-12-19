//! Placement styles: where a NEW widget lands when it is opened. Pure functions on the layout
//! tree. They add one item and never move or close an item that is already there (existing
//! widgets only get their share of the space reduced, in proportion); widgets that exist move
//! by drag and the four arrows.
//!
//! * `Split`: a plain split to the right of the focused pane (the dock itself keeps the call
//!   site's own choice for this style, so today's behaviour stays the default).
//! * `Fibonacci`: the new widget takes half of the focused one; the direction alternates
//!   right / down / right / ... (a dwindling spiral) by looking at the focused pane's parent.
//! * `MasterStack`: the first pane is the master on the left, every new widget joins a column
//!   (the stack) on the right.
//! * `Columns` / `Rows`: a new full-height column / full-width row at the end of the dock.
//! * `Carousel`: a new column at the end, and the focused column is wide with its neighbours
//!   narrow ([`Layout::carousel_focus`]); the dock re-centres when the focus moves.
//! * `Tabbed`: the new widget becomes a tab of the focused pane ("swallow").

use serde::{Deserialize, Serialize};

use super::{Axis, Direction, Layout, Node, PaneId, SplitId, SplitNode, TabsNode};

/// Share of the dock the master pane of `MasterStack` takes.
pub const MASTER_FRACTION: f32 = 0.6;
/// Share of the dock the focused column of `Carousel` takes.
pub const CAROUSEL_FOCUS: f32 = 0.6;

/// Where a new widget is put. Saved in the settings; the default is `Split`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementStyle {
    #[default]
    Split,
    Fibonacci,
    MasterStack,
    Columns,
    Rows,
    Carousel,
    Tabbed,
}

impl PlacementStyle {
    pub const ALL: [PlacementStyle; 7] = [
        PlacementStyle::Split,
        PlacementStyle::Fibonacci,
        PlacementStyle::MasterStack,
        PlacementStyle::Columns,
        PlacementStyle::Rows,
        PlacementStyle::Carousel,
        PlacementStyle::Tabbed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PlacementStyle::Split => "Split",
            PlacementStyle::Fibonacci => "Fibonacci",
            PlacementStyle::MasterStack => "Master and stack",
            PlacementStyle::Columns => "Columns",
            PlacementStyle::Rows => "Rows",
            PlacementStyle::Carousel => "Carousel",
            PlacementStyle::Tabbed => "Tabbed",
        }
    }

    /// One line for the settings page, with a tiny text pictogram.
    pub fn description(self) -> &'static str {
        match self {
            PlacementStyle::Split => "[A|B]  Opens where the view asks: a tab, or beside the current one (the default)",
            PlacementStyle::Fibonacci => "[A|B/C]  Takes half of the focused widget, turning right, down, right, down",
            PlacementStyle::MasterStack => "[A|B/C/D]  The first widget stays large on the left, the rest stack on the right",
            PlacementStyle::Columns => "[A|B|C]  Every new widget is a new full-height column",
            PlacementStyle::Rows => "[A/B/C]  Every new widget is a new full-width row",
            PlacementStyle::Carousel => "[a|A|b]  A new column; the focused one is wide, its neighbours peek at the sides",
            PlacementStyle::Tabbed => "[A B C]  Becomes a tab of the focused group; the tab strip runs along the top",
        }
    }

    /// The stable name saved in the settings.
    pub fn key(self) -> &'static str {
        match self {
            PlacementStyle::Split => "split",
            PlacementStyle::Fibonacci => "fibonacci",
            PlacementStyle::MasterStack => "master_stack",
            PlacementStyle::Columns => "columns",
            PlacementStyle::Rows => "rows",
            PlacementStyle::Carousel => "carousel",
            PlacementStyle::Tabbed => "tabbed",
        }
    }

    /// Parses a saved name; anything unknown is the default.
    pub fn from_key(key: &str) -> PlacementStyle {
        PlacementStyle::ALL.into_iter().find(|s| s.key() == key).unwrap_or_default()
    }
}

/// Adds `new` as the last child of `s`, giving it an equal share and shrinking the others in
/// proportion (their relative sizes stay).
fn push_proportional<T>(s: &mut SplitNode<T>, new: Node<T>) {
    let n = s.children.len() as f32;
    s.sizes.iter_mut().for_each(|x| *x *= n / (n + 1.0));
    s.sizes.push(1.0 / (n + 1.0));
    s.children.push(new);
}

impl<T> Layout<T> {
    /// The axis of the split holding `pane` (None for the root pane).
    pub fn parent_axis(&self, pane: PaneId) -> Option<Axis> {
        fn walk<T>(n: &Node<T>, pane: PaneId, parent: Option<Axis>) -> Option<Option<Axis>> {
            match n {
                Node::Tabs(t) => (t.id == pane).then_some(parent),
                Node::Split(s) => s.children.iter().find_map(|c| walk(c, pane, Some(s.axis))),
            }
        }
        walk(&self.root, pane, None).flatten()
    }

    /// Opens `item` according to `style`, relative to `focus` (the active pane when it is
    /// gone). Returns the pane that holds it; it becomes the active pane. Nothing that is
    /// already in the tree is moved to another pane or lost.
    pub fn place(&mut self, item: T, focus: PaneId, style: PlacementStyle) -> PaneId {
        let focus = if self.root.contains_pane(focus) { focus } else { self.active_pane };
        match style {
            PlacementStyle::Split => self.split(focus, Direction::Right, item).expect("focus exists"),
            PlacementStyle::Fibonacci => {
                let direction = match self.parent_axis(focus) {
                    Some(Axis::Horizontal) => Direction::Down,
                    _ => Direction::Right,
                };
                self.split(focus, direction, item).expect("focus exists")
            }
            PlacementStyle::Tabbed => self.add_item(focus, item, true).0,
            PlacementStyle::Columns => self.append_to_root(Axis::Horizontal, item),
            PlacementStyle::Rows => self.append_to_root(Axis::Vertical, item),
            PlacementStyle::Carousel => {
                let pane = self.append_to_root(Axis::Horizontal, item);
                self.carousel_focus(pane);
                pane
            }
            PlacementStyle::MasterStack => self.place_master_stack(item),
        }
    }

    /// The direction a style would split the focused pane in, when it splits it at all (the
    /// dock uses it for its "does it fit" check).
    pub fn placement_direction(&self, focus: PaneId, style: PlacementStyle) -> Option<Direction> {
        match style {
            PlacementStyle::Split => Some(Direction::Right),
            PlacementStyle::Fibonacci => Some(match self.parent_axis(focus) {
                Some(Axis::Horizontal) => Direction::Down,
                _ => Direction::Right,
            }),
            PlacementStyle::Columns | PlacementStyle::Carousel | PlacementStyle::MasterStack => Some(Direction::Right),
            PlacementStyle::Rows => Some(Direction::Down),
            PlacementStyle::Tabbed => None,
        }
    }

    /// A new pane holding `item` at the end of the root split along `axis` (the root becomes
    /// such a split when it is not one yet).
    fn append_to_root(&mut self, axis: Axis, item: T) -> PaneId {
        let new_id = PaneId(self.alloc());
        let split_id = SplitId(self.alloc());
        let new = Node::Tabs(TabsNode { id: new_id, items: vec![item], active: 0 });
        match &mut self.root {
            Node::Split(s) if s.axis == axis => push_proportional(s, new),
            root => {
                let old = std::mem::replace(root, Node::placeholder());
                *root = Node::Split(SplitNode { id: split_id, axis, children: vec![old, new], sizes: vec![0.5, 0.5] });
            }
        }
        self.active_pane = new_id;
        self.normalize();
        new_id
    }

    fn place_master_stack(&mut self, item: T) -> PaneId {
        let stack_is_split = matches!(&self.root, Node::Split(s)
            if s.axis == Axis::Horizontal && matches!(s.children.last(), Some(Node::Split(_))));
        let last_pane = match &self.root {
            Node::Split(s) if s.axis == Axis::Horizontal && !stack_is_split => s.children.last().map(Node::first_pane),
            _ => None,
        };
        if let Some(pane) = last_pane {
            // The stack is a single pane so far: split it downwards.
            return self.split(pane, Direction::Down, item).expect("stack pane exists");
        }
        if stack_is_split {
            let new_id = PaneId(self.alloc());
            let new = Node::Tabs(TabsNode { id: new_id, items: vec![item], active: 0 });
            if let Node::Split(root) = &mut self.root
                && let Some(Node::Split(stack)) = root.children.last_mut()
            {
                push_proportional(stack, new);
            }
            self.active_pane = new_id;
            self.normalize();
            return new_id;
        }
        // One pane (or a vertical root): everything so far is the master, the stack starts.
        let new_id = PaneId(self.alloc());
        let split_id = SplitId(self.alloc());
        let new = Node::Tabs(TabsNode { id: new_id, items: vec![item], active: 0 });
        let old = std::mem::replace(&mut self.root, Node::placeholder());
        self.root = Node::Split(SplitNode {
            id: split_id,
            axis: Axis::Horizontal,
            children: vec![old, new],
            sizes: vec![MASTER_FRACTION, 1.0 - MASTER_FRACTION],
        });
        self.active_pane = new_id;
        self.normalize();
        new_id
    }

    /// Carousel: widens the root column that holds `pane` and shares the rest between the
    /// others, so one widget is large and its neighbours peek at the sides. Returns whether
    /// anything changed (false when the root is not a row of columns).
    pub fn carousel_focus(&mut self, pane: PaneId) -> bool {
        let Node::Split(s) = &mut self.root else { return false };
        if s.axis != Axis::Horizontal {
            return false;
        }
        let Some(ix) = s.children.iter().position(|c| c.contains_pane(pane)) else { return false };
        let n = s.children.len();
        let rest = (1.0 - CAROUSEL_FOCUS) / (n - 1) as f32;
        let sizes: Vec<f32> = (0..n).map(|i| if i == ix { CAROUSEL_FOCUS } else { rest }).collect();
        if s.sizes.iter().zip(&sizes).all(|(a, b)| (a - b).abs() < 1e-4) {
            return false;
        }
        s.sizes = sizes;
        true
    }

    /// Whether the root is a row of columns (what `Carousel` works on).
    pub fn is_column_row(&self) -> bool {
        matches!(&self.root, Node::Split(s) if s.axis == Axis::Horizontal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type L = Layout<String>;

    fn fill(style: PlacementStyle, n: usize) -> L {
        let mut l: L = Layout::new();
        let first = l.active_pane();
        l.add_item(first, "w0".to_string(), true);
        for i in 1..n {
            let focus = l.active_pane();
            l.place(format!("w{i}"), focus, style);
        }
        l
    }

    fn names(l: &L) -> Vec<String> {
        let mut v: Vec<String> = l.items().into_iter().map(|(_, _, s)| s.clone()).collect();
        v.sort();
        v
    }

    fn snapshot(l: &L) -> String {
        format!("{:?}", l.to_snapshot(|s| s.clone()))
    }

    #[test]
    fn every_style_keeps_every_widget_once_and_is_deterministic() {
        for style in PlacementStyle::ALL {
            for n in [1usize, 2, 5] {
                let l = fill(style, n);
                let mut want: Vec<String> = (0..n).map(|i| format!("w{i}")).collect();
                want.sort();
                assert_eq!(names(&l), want, "{style:?} with {n}");
                assert_eq!(snapshot(&l), snapshot(&fill(style, n)), "{style:?} with {n} is deterministic");
                assert!(l.pane_ids().contains(&l.active_pane()));
            }
        }
    }

    #[test]
    fn existing_widgets_are_never_moved_between_panes() {
        for style in PlacementStyle::ALL {
            let mut l = fill(PlacementStyle::Split, 3);
            let before: Vec<(PaneId, Vec<String>)> = l.pane_ids().into_iter().map(|p| (p, l.pane(p).unwrap().items.clone())).collect();
            let focus = l.pane_ids()[1];
            l.place("new".to_string(), focus, style);
            for (p, items) in before {
                let now = &l.pane(p).expect("pane kept").items;
                assert!(items.iter().all(|i| now.contains(i)), "{style:?} kept the contents of {p:?}");
            }
        }
    }

    #[test]
    fn fibonacci_alternates_right_and_down() {
        let l = fill(PlacementStyle::Fibonacci, 4);
        // w0 | (w1 / (w2 | w3))
        let Node::Split(root) = l.root() else { panic!("split") };
        assert_eq!(root.axis, Axis::Horizontal);
        let Node::Split(col) = &root.children[1] else { panic!("column") };
        assert_eq!(col.axis, Axis::Vertical);
        let Node::Split(row) = &col.children[1] else { panic!("row") };
        assert_eq!(row.axis, Axis::Horizontal);
        assert_eq!(l.pane_ids().len(), 4);
        // Each new widget took half of the one before it.
        assert!((root.sizes[0] - 0.5).abs() < 1e-6 && (col.sizes[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn tabbed_adds_a_tab_to_the_focused_group() {
        let mut l = fill(PlacementStyle::Split, 2);
        let panes = l.pane_ids();
        let pane = l.place("tab".to_string(), panes[0], PlacementStyle::Tabbed);
        assert_eq!(pane, panes[0]);
        assert_eq!(l.pane_ids(), panes, "no new pane");
        assert_eq!(l.pane(pane).unwrap().items, vec!["w0".to_string(), "tab".to_string()]);
        assert_eq!(l.pane(pane).unwrap().active, 1);
        assert_eq!(l.active_pane(), pane);
    }

    #[test]
    fn columns_rows_and_master_stack_shapes() {
        let l = fill(PlacementStyle::Columns, 4);
        let Node::Split(s) = l.root() else { panic!() };
        assert_eq!((s.axis, s.children.len()), (Axis::Horizontal, 4));
        assert!(s.sizes.iter().all(|x| (x - 0.25).abs() < 1e-5));
        let l = fill(PlacementStyle::Rows, 3);
        let Node::Split(s) = l.root() else { panic!() };
        assert_eq!((s.axis, s.children.len()), (Axis::Vertical, 3));
        // Master left, stack right.
        let l = fill(PlacementStyle::MasterStack, 4);
        let Node::Split(root) = l.root() else { panic!() };
        assert_eq!(root.axis, Axis::Horizontal);
        assert!((root.sizes[0] - MASTER_FRACTION).abs() < 1e-6);
        let Node::Split(stack) = &root.children[1] else { panic!("stack") };
        assert_eq!((stack.axis, stack.children.len()), (Axis::Vertical, 3));
        assert_eq!(l.pane(l.pane_ids()[0]).unwrap().items, vec!["w0".to_string()]);
    }

    #[test]
    fn carousel_widens_the_focused_column() {
        let mut l = fill(PlacementStyle::Carousel, 4);
        let panes = l.pane_ids();
        let Node::Split(s) = l.root() else { panic!() };
        assert!((s.sizes[3] - CAROUSEL_FOCUS).abs() < 1e-5, "the newest is the focus");
        assert!((s.sizes.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(l.carousel_focus(panes[0]));
        let Node::Split(s) = l.root() else { panic!() };
        assert!((s.sizes[0] - CAROUSEL_FOCUS).abs() < 1e-5);
        assert!(!l.carousel_focus(panes[0]), "already centred");
    }

    #[test]
    fn style_names_round_trip_and_unknown_is_the_default() {
        for style in PlacementStyle::ALL {
            assert_eq!(PlacementStyle::from_key(style.key()), style);
        }
        assert_eq!(PlacementStyle::from_key("mosaic"), PlacementStyle::Split);
        assert_eq!(PlacementStyle::default(), PlacementStyle::Split);
    }
}
