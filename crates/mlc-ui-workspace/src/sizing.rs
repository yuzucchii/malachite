//! Minimum dimensions are in logical pixels, inclusive of the pane's tab strip.
//! No GPUI dependency here: drag previews and actual placement share this calculation.
//! Per-kind base sizes come from the registry ([`crate::KindTraits::min_size`]); the dock
//! turns them into a [`Minimum`] with [`Minimum::of`].
use crate::layout::{Axis, Node, PaneId};

/// Width (or height) of a split divider's hit area.
pub(crate) const DIVIDER: f32 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Minimum {
    pub width: f32,
    pub height: f32,
}

impl Minimum {
    /// A kind's minimum: `base` (from its [`crate::KindTraits`]; `None` = 200×160), never
    /// below `floor`, growing with text sizes above 15 px.
    pub fn of(base: Option<(f32, f32)>, floor: f32, text_size: f32) -> Self {
        let (width, height) = base.unwrap_or((200., 160.));
        // Zooming out shouldn't defeat the minimum. At larger sizes reserve
        // space for growing labels, without scaling fixed-size icons/padding.
        let delta = (text_size - 15.).max(0.);
        Self {
            // Keep the three standard panes usable together at maximum zoom.
            width: (width + 6. * delta).max(floor),
            height: (height + 8. * delta).max(floor),
        }
    }

    pub fn along(self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.width,
            Axis::Vertical => self.height,
        }
    }

    fn shared(self, other: Self) -> Self {
        Self { width: self.width.max(other.width), height: self.height.max(other.height) }
    }

    fn beside(self, other: Self, axis: Axis) -> Self {
        let mut size = self.shared(other);
        match axis {
            Axis::Horizontal => size.width = self.width + DIVIDER + other.width,
            Axis::Vertical => size.height = self.height + DIVIDER + other.height,
        }
        size
    }
}

/// Every tab must fit without moving dividers when the selection changes.
/// For a proposed move, omit the source item and insert its size beside the
/// target. A pane emptied by the move disappears, just like in Layout.
pub(crate) fn minimum<T>(
    node: &Node<T>,
    item: &impl Fn(&T) -> Option<Minimum>,
    insert: Option<(PaneId, Axis, Minimum)>,
) -> Option<Minimum> {
    match node {
        Node::Tabs(tabs) => {
            let base = if tabs.items.is_empty() {
                Minimum::of(None, 0., 15.)
            } else {
                tabs.items.iter().filter_map(item).reduce(Minimum::shared)?
            };
            match insert {
                Some((pane, axis, extra)) if pane == tabs.id => Some(base.beside(extra, axis)),
                _ => Some(base),
            }
        }
        Node::Split(s) => s.children.iter().filter_map(|child| minimum(child, item, insert)).reduce(|a, b| a.beside(b, s.axis)),
    }
}

/// Reconstruct the rendered flex sizes before moving a divider. Children
/// already clamped to a minimum release no additional space. The pointer
/// is relative to the full split; fractions exclude the divider handles.
pub(crate) fn resize(sizes: &mut [f32], minima: &[f32], handle: usize, extent: f32, pointer: f32) -> bool {
    if handle >= sizes.len().saturating_sub(1) || minima.len() != sizes.len() || !pointer.is_finite() || !extent.is_finite() {
        return false;
    }
    let available = extent - DIVIDER * (sizes.len() - 1) as f32;
    if available <= minima.iter().sum::<f32>() {
        return false;
    }
    let mut lengths = vec![0.; sizes.len()];
    let mut free = available;
    let mut weight: f32 = sizes.iter().sum();
    loop {
        let mut changed = false;
        for i in 0..sizes.len() {
            if lengths[i] == 0. && free * sizes[i] < minima[i] * weight {
                lengths[i] = minima[i];
                free -= minima[i];
                weight -= sizes[i];
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (length, share) in lengths.iter_mut().zip(sizes.iter()) {
        if *length == 0. {
            *length = free * *share / weight;
        }
    }
    let start = lengths[..handle].iter().sum::<f32>() + DIVIDER * (handle as f32 + 0.5);
    let pair = lengths[handle] + lengths[handle + 1];
    let lower = minima[handle];
    let upper = pair - minima[handle + 1];
    if upper <= lower {
        return false;
    }
    let left = (pointer - start).clamp(lower, upper);
    if (left - lengths[handle]).abs() < 0.01 {
        return false;
    }
    lengths[handle] = left;
    lengths[handle + 1] = pair - left;
    for (size, length) in sizes.iter_mut().zip(lengths) {
        *size = length / available;
    }
    true
}

/// The Desktop Preview's per-kind base sizes, as the owning crates register them in
/// [`crate::KindTraits::min_size`]. Tests only: the dock reads the registry.
#[cfg(test)]
pub(crate) fn preview_base(kind: &str) -> Option<(f32, f32)> {
    Some(match kind {
        "sidebar" => (248., 300.),
        "chat" => (352., 320.),
        "files" => (260., 260.),
        "orchestration" => (340., 320.),
        "agents" => (360., 300.),
        "forum" => (340., 264.),
        "diff" => (336., 248.),
        "symbols" => (280., 212.),
        "approvals" | "outbox" => (302., 276.),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Direction, Layout};

    fn of(kind: &str, floor: f32, text_size: f32) -> Minimum {
        Minimum::of(preview_base(kind), floor, text_size)
    }

    fn widget(kind: &str) -> Minimum {
        of(kind, 120., 15.)
    }

    #[test]
    fn desktop_fits_at_every_text_size() {
        for font in 13..=18 {
            let width = |kind| of(kind, 120., font as f32).width;
            let inspector = width("agents").max(width("symbols")).max(width("diff"));
            assert!(width("sidebar") + width("chat") + inspector + 2. * DIVIDER <= 1024.);
        }
    }

    #[test]
    fn nested_limits_reserve_inactive_tabs_and_dividers() {
        let mut layout = Layout::new();
        let left = layout.active_pane();
        layout.add_item(left, "sidebar", true);
        let right = layout.split(left, Direction::Right, "chat").unwrap();
        let lower = layout.split(right, Direction::Down, "agents").unwrap();
        layout.add_item(lower, "symbols", true);
        let size = minimum(layout.root(), &|kind| Some(widget(kind)), None).unwrap();
        assert_eq!(size, Minimum { width: 248. + DIVIDER + 360., height: 320. + DIVIDER + 300. });
        assert!(of("sidebar", 120., 18.).width > widget("sidebar").width);
    }

    #[test]
    fn proposed_move_does_not_count_source_twice() {
        let mut layout = Layout::new();
        let left = layout.active_pane();
        layout.add_item(left, "sidebar", true);
        layout.split(left, Direction::Right, "chat").unwrap();
        let moved =
            minimum(layout.root(), &|kind| (*kind != "chat").then(|| widget(kind)), Some((left, Axis::Vertical, widget("chat")))).unwrap();
        assert_eq!(moved, Minimum { width: 352., height: 625. });
        let added = minimum(layout.root(), &|kind| Some(widget(kind)), Some((left, Axis::Vertical, widget("chat")))).unwrap();
        assert_eq!(added.width, 709.);
    }

    #[test]
    fn divider_clamps_asymmetric_neighbors_and_keeps_third_size() {
        let mut sizes = vec![0.1, 0.6, 0.3];
        let min = [250., 350., 300.];
        assert!(resize(&mut sizes, &min, 1, 1010., 300.));
        for (actual, expected) in sizes.iter().zip([0.25, 0.35, 0.40]) {
            assert!((actual - expected).abs() < 1e-5);
        }
        assert!(resize(&mut sizes, &min, 1, 1010., 9999.));
        assert!((sizes[2] - 0.3).abs() < 1e-5);
        assert!(!resize(&mut sizes, &min, 0, 910., 500.));
        assert!(!resize(&mut sizes, &min, 1, 800., 50.));
        assert!(!resize(&mut sizes, &min, 1, 1010., f32::NAN));
    }

    #[test]
    fn unregistered_kinds_use_the_default_and_the_floor() {
        assert_eq!(Minimum::of(None, 120., 15.), Minimum { width: 200., height: 160. });
        assert_eq!(Minimum::of(None, 250., 13.), Minimum { width: 250., height: 250. });
        assert_eq!(Minimum::of(Some((100., 100.)), 0., 17.), Minimum { width: 112., height: 116. });
    }
}
