//! The split layout of a project window's conversation panes: a tree of splits whose
//! leaves are panes, each with its own tabs (like Zed's).

use serde::{Deserialize, Serialize};

/// Identifies a pane within one project window.
pub type PaneId = u64;

/// How the children of a split are arranged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SplitAxis {
    /// Side by side.
    Horizontal,
    /// Stacked.
    Vertical,
}

/// Where a new pane goes relative to an existing one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    Left,
    Right,
    Up,
    Down,
}

impl SplitDirection {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Up, Self::Down];

    pub fn axis(self) -> SplitAxis {
        match self {
            Self::Left | Self::Right => SplitAxis::Horizontal,
            Self::Up | Self::Down => SplitAxis::Vertical,
        }
    }

    /// Whether the new pane comes before the existing one.
    pub fn before(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Up => "Up",
            Self::Down => "Down",
        }
    }
}

/// A node of the pane layout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum PaneNode {
    /// A pane showing tabs.
    Pane { id: PaneId },
    /// Panes laid out along `axis`; `sizes` are the children's shares, summing to 1.
    Split {
        axis: SplitAxis,
        children: Vec<PaneNode>,
        sizes: Vec<f32>,
    },
}

impl Default for PaneNode {
    fn default() -> Self {
        Self::Pane { id: 0 }
    }
}

impl PaneNode {
    pub fn pane(id: PaneId) -> Self {
        Self::Pane { id }
    }

    /// The panes in layout order (left to right, top to bottom).
    pub fn panes(&self) -> Vec<PaneId> {
        let mut panes = Vec::new();
        self.collect(&mut panes);
        panes
    }

    fn collect(&self, panes: &mut Vec<PaneId>) {
        match self {
            Self::Pane { id } => panes.push(*id),
            Self::Split { children, .. } => {
                for child in children {
                    child.collect(panes);
                }
            }
        }
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Self::Pane { id } => *id == pane,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(pane)),
        }
    }

    /// The node at `path` (child indices from this node).
    pub fn node_at(&self, path: &[usize]) -> Option<&Self> {
        match path.split_first() {
            None => Some(self),
            Some((index, rest)) => match self {
                Self::Split { children, .. } => children.get(*index)?.node_at(rest),
                Self::Pane { .. } => None,
            },
        }
    }

    fn node_at_mut(&mut self, path: &[usize]) -> Option<&mut Self> {
        match path.split_first() {
            None => Some(self),
            Some((index, rest)) => match self {
                Self::Split { children, .. } => children.get_mut(*index)?.node_at_mut(rest),
                Self::Pane { .. } => None,
            },
        }
    }

    /// Adds pane `new` next to `target`, taking half of its room. In a split along the same
    /// axis it becomes a sibling; otherwise `target` is split. Returns whether `target`
    /// was found.
    pub fn split(&mut self, target: PaneId, new: PaneId, direction: SplitDirection) -> bool {
        let axis = direction.axis();
        let before = direction.before();
        match self {
            Self::Pane { id } if *id == target => {
                let old = Self::pane(target);
                let new = Self::pane(new);
                *self = Self::Split {
                    axis,
                    children: if before {
                        vec![new, old]
                    } else {
                        vec![old, new]
                    },
                    sizes: vec![0.5, 0.5],
                };
                true
            }
            Self::Pane { .. } => false,
            Self::Split {
                axis: split_axis,
                children,
                sizes,
            } => {
                if *split_axis == axis
                    && let Some(index) = children
                        .iter()
                        .position(|child| *child == Self::pane(target))
                {
                    let half = sizes[index] / 2.0;
                    sizes[index] = half;
                    let at = if before { index } else { index + 1 };
                    children.insert(at, Self::pane(new));
                    sizes.insert(at, half);
                    return true;
                }
                children
                    .iter_mut()
                    .any(|child| child.split(target, new, direction))
            }
        }
    }

    /// Removes pane `target`, giving its room to its neighbor. The last pane stays.
    /// Returns whether it was removed.
    pub fn remove(&mut self, target: PaneId) -> bool {
        let removed = self.retain(&|id| id != target);
        if !removed {
            // Only the last pane would have been left out; keep it.
            *self = Self::pane(target);
            return false;
        }
        true
    }

    /// Keeps only the panes for which `keep` holds, giving the room of removed panes to
    /// their neighbors. Returns `false` (leaving this node unchanged in meaning but
    /// possibly empty) when no pane is left.
    pub fn retain(&mut self, keep: &dyn Fn(PaneId) -> bool) -> bool {
        let survives = match self {
            Self::Pane { id } => keep(*id),
            Self::Split {
                children, sizes, ..
            } => {
                if sizes.len() != children.len() {
                    *sizes = vec![1.0; children.len()];
                }
                let mut index = 0;
                while index < children.len() {
                    if children[index].retain(keep) {
                        index += 1;
                        continue;
                    }
                    children.remove(index);
                    let freed = sizes.remove(index);
                    if !children.is_empty() {
                        let neighbor = index.saturating_sub(1).min(children.len() - 1);
                        sizes[neighbor] += freed;
                    }
                }
                !children.is_empty()
            }
        };
        if survives {
            self.normalize();
        }
        survives
    }

    /// Repairs sizes, unwraps splits with one child and merges splits nested along the
    /// same axis.
    pub fn normalize(&mut self) {
        let Self::Split {
            axis,
            children,
            sizes,
        } = self
        else {
            return;
        };
        for child in children.iter_mut() {
            child.normalize();
        }
        if sizes.len() != children.len() || sizes.iter().any(|s| !s.is_finite() || *s <= 0.0) {
            *sizes = vec![1.0; children.len()];
        }
        let mut merged = Vec::with_capacity(children.len());
        let mut merged_sizes = Vec::with_capacity(children.len());
        for (child, size) in children.drain(..).zip(sizes.drain(..)) {
            match child {
                Self::Split {
                    axis: child_axis,
                    children: grandchildren,
                    sizes: grand_sizes,
                } if child_axis == *axis => {
                    for (grandchild, share) in grandchildren.into_iter().zip(grand_sizes) {
                        merged.push(grandchild);
                        merged_sizes.push(size * share);
                    }
                }
                Self::Split {
                    children: ref grandchildren,
                    ..
                } if grandchildren.is_empty() => {}
                child => {
                    merged.push(child);
                    merged_sizes.push(size);
                }
            }
        }
        let total: f32 = merged_sizes.iter().sum();
        if total > 0.0 {
            for size in &mut merged_sizes {
                *size /= total;
            }
        }
        if merged.len() == 1 {
            *self = merged.pop().expect("one child");
            return;
        }
        *children = merged;
        *sizes = merged_sizes;
    }

    /// Moves divider `divider` (between children `divider` and `divider + 1`) of the
    /// split at `path` to `position` (0–1 along the split), keeping both children at
    /// least `min` (a share of the split).
    pub fn resize(&mut self, path: &[usize], divider: usize, position: f32, min: f32) {
        let Some(Self::Split { sizes, .. }) = self.node_at_mut(path) else {
            return;
        };
        if divider + 1 >= sizes.len() {
            return;
        }
        let start: f32 = sizes[..divider].iter().sum();
        let pair = sizes[divider] + sizes[divider + 1];
        let min = min.min(pair / 2.0);
        let first = (position - start).clamp(min, pair - min);
        sizes[divider] = first;
        sizes[divider + 1] = pair - first;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(axis: SplitAxis, children: Vec<PaneNode>, sizes: Vec<f32>) -> PaneNode {
        PaneNode::Split {
            axis,
            children,
            sizes,
        }
    }

    use PaneNode as N;
    use SplitAxis::{Horizontal as H, Vertical as V};

    #[test]
    fn splitting_adds_siblings_along_the_same_axis() {
        let mut tree = N::pane(0);
        assert!(tree.split(0, 1, SplitDirection::Right));
        assert_eq!(tree, split(H, vec![N::pane(0), N::pane(1)], vec![0.5, 0.5]));
        // Same axis: a third column taking half of pane 0's room, on its left.
        assert!(tree.split(0, 2, SplitDirection::Left));
        assert_eq!(
            tree,
            split(
                H,
                vec![N::pane(2), N::pane(0), N::pane(1)],
                vec![0.25, 0.25, 0.5]
            )
        );
        // Across: pane 1 becomes a column.
        assert!(tree.split(1, 3, SplitDirection::Down));
        assert_eq!(tree.panes(), [2, 0, 1, 3]);
        assert_eq!(
            tree.node_at(&[2]),
            Some(&split(V, vec![N::pane(1), N::pane(3)], vec![0.5, 0.5]))
        );
        assert!(!tree.split(9, 4, SplitDirection::Up));
    }

    #[test]
    fn removing_gives_room_to_a_neighbor_and_collapses_splits() {
        let mut tree = N::pane(0);
        tree.split(0, 1, SplitDirection::Right);
        tree.split(1, 2, SplitDirection::Down);
        tree.split(0, 3, SplitDirection::Left);
        assert_eq!(tree.panes(), [3, 0, 1, 2]);
        assert!(tree.remove(2));
        // The column of 1 and 2 collapses into pane 1.
        assert_eq!(
            tree,
            split(
                H,
                vec![N::pane(3), N::pane(0), N::pane(1)],
                vec![0.25, 0.25, 0.5]
            )
        );
        assert!(tree.remove(0));
        assert_eq!(tree, split(H, vec![N::pane(3), N::pane(1)], vec![0.5, 0.5]));
        assert!(tree.remove(3));
        assert_eq!(tree, N::pane(1));
        assert!(!tree.remove(1), "the last pane stays");
        assert_eq!(tree, N::pane(1));
    }

    #[test]
    fn normalizing_merges_same_axis_splits_and_repairs_sizes() {
        let mut tree = split(
            H,
            vec![
                N::pane(0),
                split(H, vec![N::pane(1), N::pane(2)], vec![1.0, 3.0]),
            ],
            vec![1.0],
        );
        tree.normalize();
        assert_eq!(
            tree,
            split(
                H,
                vec![N::pane(0), N::pane(1), N::pane(2)],
                vec![0.5, 0.125, 0.375]
            )
        );
        let mut empty = split(V, vec![], vec![]);
        assert!(!empty.retain(&|_| true));
    }

    #[test]
    fn dividers_move_within_their_pair() {
        let mut tree = N::pane(0);
        tree.split(0, 1, SplitDirection::Right);
        tree.split(1, 2, SplitDirection::Right);
        // Sizes [0.5, 0.25, 0.25]; move the second divider (at 0.75) to 0.6.
        tree.resize(&[], 1, 0.6, 0.05);
        let N::Split { sizes, .. } = &tree else {
            panic!("a split")
        };
        assert!((sizes[1] - 0.1).abs() < 1e-6 && (sizes[2] - 0.4).abs() < 1e-6);
        // Clamped so neither side gets smaller than the minimum.
        tree.resize(&[], 0, 0.0, 0.1);
        let N::Split { sizes, .. } = &tree else {
            panic!("a split")
        };
        assert!((sizes[0] - 0.1).abs() < 1e-6 && (sizes[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn round_trips_as_json() {
        let mut tree = N::pane(0);
        tree.split(0, 1, SplitDirection::Down);
        let json = serde_json::to_string(&tree).unwrap();
        assert_eq!(
            json,
            r#"{"type":"split","axis":"vertical","children":[{"type":"pane","id":0},{"type":"pane","id":1}],"sizes":[0.5,0.5]}"#
        );
        assert_eq!(serde_json::from_str::<PaneNode>(&json).unwrap(), tree);
    }
}
