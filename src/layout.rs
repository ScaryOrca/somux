//! Binary split tree describing pane geometry inside one buffer.

use crate::event::PaneId;

pub const MIN_PANE_WIDTH: u16 = 8;
pub const MIN_PANE_HEIGHT: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDir {
    /// Left / right panes, separated by a vertical line.
    SideBySide,
    /// Top / bottom panes, separated by a horizontal line.
    Stacked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Leaf(PaneId),
    Split {
        dir: SplitDir,
        /// Fraction of the space (after the 1-cell separator) given to `first`.
        ratio_num: u16,
        ratio_den: u16,
        first: Box<Node>,
        second: Box<Node>,
    },
}

/// Result of a single split: the two child rectangles and the separator cell run.
#[derive(Debug, Clone, Copy)]
pub struct SplitRects {
    pub first: Rect,
    pub second: Rect,
    pub sep_x: u16,
    pub sep_y: u16,
    pub sep_w: u16,
    pub sep_h: u16,
}

/// Split a rectangle in half with a 1-cell separator between the halves.
///
/// The ratio uses integer math so that layout and pane spawning always agree.
pub fn split_rect(rect: Rect, dir: SplitDir, ratio_num: u16, ratio_den: u16) -> Option<SplitRects> {
    let ratio_num = ratio_num.max(1);
    let ratio_den = ratio_den.max(ratio_num);
    match dir {
        SplitDir::SideBySide => {
            if rect.w < 3 {
                return None;
            }
            let avail = rect.w - 1;
            let a = ((avail as u32 * ratio_num as u32) / ratio_den as u32).max(1) as u16;
            let a = a.min(avail.saturating_sub(1));
            let b = avail - a;
            let first = Rect::new(rect.x, rect.y, a, rect.h);
            let second = Rect::new(rect.x + a + 1, rect.y, b, rect.h);
            Some(SplitRects {
                first,
                second,
                sep_x: rect.x + a,
                sep_y: rect.y,
                sep_w: 1,
                sep_h: rect.h,
            })
        }
        SplitDir::Stacked => {
            if rect.h < 3 {
                return None;
            }
            let avail = rect.h - 1;
            let a = ((avail as u32 * ratio_num as u32) / ratio_den as u32).max(1) as u16;
            let a = a.min(avail.saturating_sub(1));
            let b = avail - a;
            let first = Rect::new(rect.x, rect.y, rect.w, a);
            let second = Rect::new(rect.x, rect.y + a + 1, rect.w, b);
            Some(SplitRects {
                first,
                second,
                sep_x: rect.x,
                sep_y: rect.y + a,
                sep_w: rect.w,
                sep_h: 1,
            })
        }
    }
}

pub fn split_rect_half(rect: Rect, dir: SplitDir) -> Option<SplitRects> {
    split_rect(rect, dir, 1, 2)
}

/// A separator between two groups of panes.
#[derive(Debug, Clone, Copy)]
pub struct Separator {
    pub dir: SplitDir,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Default)]
pub struct Layout {
    pub panes: Vec<(PaneId, Rect)>,
    pub separators: Vec<Separator>,
}

pub fn collect(node: &Node, area: Rect) -> Layout {
    let mut layout = Layout::default();
    collect_into(node, area, &mut layout);
    layout
}

fn collect_into(node: &Node, area: Rect, out: &mut Layout) {
    match node {
        Node::Leaf(id) => out.panes.push((*id, area)),
        Node::Split {
            dir,
            ratio_num,
            ratio_den,
            first,
            second,
        } => {
            let Some(sp) = split_rect(area, *dir, *ratio_num, *ratio_den) else {
                // Degenerate size: show only the first subtree.
                collect_into(first, area, out);
                return;
            };
            out.separators.push(Separator {
                dir: *dir,
                x: sp.sep_x,
                y: sp.sep_y,
                w: sp.sep_w,
                h: sp.sep_h,
            });
            collect_into(first, sp.first, out);
            collect_into(second, sp.second, out);
        }
    }
}

impl Node {
    pub fn leaf(id: PaneId) -> Self {
        Node::Leaf(id)
    }

    pub fn split(dir: SplitDir, first: Node, second: Node) -> Self {
        Node::Split {
            dir,
            ratio_num: 1,
            ratio_den: 2,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    pub fn first_leaf(&self) -> Option<PaneId> {
        match self {
            Node::Leaf(id) => Some(*id),
            Node::Split { first, .. } => first.first_leaf(),
        }
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Node::Leaf(id) => *id == pane,
            Node::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
        }
    }

    /// Returns a leaf from the closest sibling subtree of `target`, if any.
    /// Used to pick the next focused pane when the active pane closes.
    pub fn sibling_leaf(&self, target: PaneId) -> Option<PaneId> {
        match self {
            Node::Leaf(_) => None,
            Node::Split { first, second, .. } => {
                if first.contains(target) {
                    first.sibling_leaf(target).or_else(|| second.first_leaf())
                } else if second.contains(target) {
                    second.sibling_leaf(target).or_else(|| first.first_leaf())
                } else {
                    None
                }
            }
        }
    }

    pub fn leaves(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    /// Replaces the leaf `target` with a split whose first child is the old leaf
    /// and whose second child is `new_pane`.
    pub fn split_leaf(&mut self, target: PaneId, dir: SplitDir, new_pane: PaneId) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                let old = Node::Leaf(target);
                let new = Node::Leaf(new_pane);
                *self = Node::split(dir, old, new);
                true
            }
            Node::Leaf(_) => false,
            Node::Split { first, second, .. } => {
                first.split_leaf(target, dir, new_pane) || second.split_leaf(target, dir, new_pane)
            }
        }
    }

    /// Removes `target` from the tree, collapsing any split that loses a child.
    ///
    /// Removing the only leaf in the tree is a no-op returning false; callers
    /// remove the whole buffer in that case.
    pub fn remove_leaf(&mut self, target: PaneId) -> bool {
        match self {
            Node::Leaf(id) => *id == target,
            Node::Split { first, second, .. } => {
                if let Node::Leaf(id) = **first
                    && id == target
                {
                    let other = (**second).clone();
                    *self = other;
                    return true;
                }
                if let Node::Leaf(id) = **second
                    && id == target
                {
                    let other = (**first).clone();
                    *self = other;
                    return true;
                }
                first.remove_leaf(target) || second.remove_leaf(target)
            }
        }
    }

    /// Adjusts the ratio of the nearest split matching `dir` on the path to `target`.
    /// Returns true if something changed.
    pub fn adjust_ratio(&mut self, target: PaneId, dir: SplitDir, delta_num: i32) -> bool {
        match self {
            Node::Leaf(_) => false,
            Node::Split {
                dir: split_dir,
                ratio_num,
                ratio_den,
                first,
                second,
            } => {
                let in_first = first.contains(target);
                let in_second = second.contains(target);
                if !in_first && !in_second {
                    return false;
                }
                // Prefer the deepest matching split; otherwise adjust the first
                // matching split on the path.
                let child_changed = if in_first {
                    first.adjust_ratio(target, dir, delta_num)
                } else {
                    second.adjust_ratio(target, dir, delta_num)
                };
                if child_changed {
                    return true;
                }
                if *split_dir == dir {
                    let den = (*ratio_den).max(2);
                    let cur = (*ratio_num as i32 * 100) / den as i32;
                    let next = (cur + delta_num * 5).clamp(10, 90);
                    *ratio_num = next as u16;
                    *ratio_den = 100;
                    return true;
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_half_widths() {
        let sp = split_rect_half(Rect::new(10, 0, 20, 10), SplitDir::SideBySide).unwrap();
        assert_eq!(sp.first, Rect::new(10, 0, 9, 10));
        assert_eq!(sp.sep_x, 19);
        assert_eq!(sp.second, Rect::new(20, 0, 10, 10));
        assert_eq!(sp.first.w + 1 + sp.second.w, 20);
    }

    #[test]
    fn split_half_heights() {
        let sp = split_rect_half(Rect::new(0, 0, 20, 9), SplitDir::Stacked).unwrap();
        assert_eq!(sp.first, Rect::new(0, 0, 20, 4));
        assert_eq!(sp.sep_y, 4);
        assert_eq!(sp.second, Rect::new(0, 5, 20, 4));
        assert_eq!(sp.first.h + 1 + sp.second.h, 9);
    }

    #[test]
    fn nested_layout() {
        let mut tree = Node::leaf(1);
        assert!(tree.split_leaf(1, SplitDir::SideBySide, 2));
        assert!(tree.split_leaf(2, SplitDir::Stacked, 3));
        let layout = collect(&tree, Rect::new(0, 0, 30, 20));
        assert_eq!(layout.panes.len(), 3);
        assert_eq!(layout.separators.len(), 2);
        // Pane 1 is the left column (15 wide), panes 2/3 share the right column.
        let p1 = layout.panes.iter().find(|(id, _)| *id == 1).unwrap().1;
        let p2 = layout.panes.iter().find(|(id, _)| *id == 2).unwrap().1;
        let p3 = layout.panes.iter().find(|(id, _)| *id == 3).unwrap().1;
        assert_eq!(p1, Rect::new(0, 0, 14, 20));
        assert_eq!(p2.x, p3.x);
        assert_eq!(p3.y, p2.y + p2.h + 1);
        assert!(p2.y + p2.h <= 20);
    }

    #[test]
    fn remove_leaf_collapses_split() {
        let mut tree = Node::leaf(1);
        tree.split_leaf(1, SplitDir::SideBySide, 2);
        tree.split_leaf(2, SplitDir::Stacked, 3);
        assert!(tree.remove_leaf(3));
        assert!(tree.contains(1) && tree.contains(2) && !tree.contains(3));
        assert!(tree.remove_leaf(2));
        assert!(tree.contains(1));
        let layout = collect(&tree, Rect::new(0, 0, 20, 10));
        assert_eq!(layout.panes, vec![(1, Rect::new(0, 0, 20, 10))]);
        assert!(layout.separators.is_empty());
    }

    #[test]
    fn sibling_leaf_finds_closest_sibling() {
        let mut tree = Node::leaf(1);
        assert_eq!(tree.sibling_leaf(1), None);
        tree.split_leaf(1, SplitDir::SideBySide, 2);
        tree.split_leaf(2, SplitDir::Stacked, 3);
        // 3 and 2 are siblings; 1's sibling is the first leaf of the right
        // subtree (2).
        assert_eq!(tree.sibling_leaf(3), Some(2));
        assert_eq!(tree.sibling_leaf(2), Some(3));
        assert_eq!(tree.sibling_leaf(1), Some(2));
        assert_eq!(tree.sibling_leaf(99), None);
    }

    #[test]
    fn remove_missing_leaf() {
        let mut tree = Node::leaf(1);
        assert!(!tree.remove_leaf(99));
        assert!(tree.contains(1));
    }

    #[test]
    fn adjust_ratio_changes_layout() {
        let mut tree = Node::leaf(1);
        tree.split_leaf(1, SplitDir::SideBySide, 2);
        let before = collect(&tree, Rect::new(0, 0, 21, 5));
        assert!(tree.adjust_ratio(1, SplitDir::SideBySide, 1));
        let after = collect(&tree, Rect::new(0, 0, 21, 5));
        let w_before = before.panes[0].1.w;
        let w_after = after.panes[0].1.w;
        assert!(w_after > w_before);
        // Wrong direction does nothing.
        assert!(!tree.adjust_ratio(1, SplitDir::Stacked, 1));
    }

    #[test]
    fn tiny_rect_does_not_panic() {
        let mut tree = Node::leaf(1);
        tree.split_leaf(1, SplitDir::SideBySide, 2);
        let layout = collect(&tree, Rect::new(0, 0, 1, 1));
        assert_eq!(layout.panes.len(), 1);
    }
}
