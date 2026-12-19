use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitAxis {
    /// Side-by-side (vertical divider between left & right, Herdr `prefix+v`)
    Vertical,
    /// Stacked (horizontal divider between top & bottom, Herdr `prefix+-`)
    Horizontal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    Left,
    Right,
    Up,
    Down,
}

impl SplitDirection {
    pub fn axis(self) -> SplitAxis {
        match self {
            Self::Left | Self::Right => SplitAxis::Vertical,
            Self::Up | Self::Down => SplitAxis::Horizontal,
        }
    }

    pub fn insert_first(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }

    pub fn rpc_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDir {
    Left,
    Down,
    Up,
    Right,
}

/// Binary split-pane tree matching Herdr's recursive pane splits.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitNode {
    Leaf(String),
    Split {
        axis: SplitAxis,
        /// Percentage allocated to `first` (clamped 15..=85).
        ratio: u16,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn contains(&self, pane_id: &str) -> bool {
        match self {
            SplitNode::Leaf(id) => id == pane_id,
            SplitNode::Split { first, second, .. } => {
                first.contains(pane_id) || second.contains(pane_id)
            }
        }
    }

    pub fn leaves(&self, out: &mut Vec<String>) {
        match self {
            SplitNode::Leaf(id) => out.push(id.clone()),
            SplitNode::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    /// Zero-allocation check whether this tree contains the exact set of leaves in `expected`.
    pub fn matches_leaf_set(&self, expected: &[String]) -> bool {
        fn count_and_check(node: &SplitNode, expected: &[String]) -> Option<usize> {
            match node {
                SplitNode::Leaf(id) => {
                    if expected.iter().any(|e| e == id) {
                        Some(1)
                    } else {
                        None
                    }
                }
                SplitNode::Split { first, second, .. } => {
                    let a = count_and_check(first, expected)?;
                    let b = count_and_check(second, expected)?;
                    Some(a + b)
                }
            }
        }
        count_and_check(self, expected) == Some(expected.len())
    }

    /// Split the target leaf along `axis`, placing `new_pane_id` in `second`.
    pub fn split_leaf(&mut self, target_id: &str, new_pane_id: String, axis: SplitAxis) -> bool {
        let dir = match axis {
            SplitAxis::Vertical => SplitDirection::Right,
            SplitAxis::Horizontal => SplitDirection::Down,
        };
        self.split_leaf_dir(target_id, new_pane_id, dir)
    }

    /// Count consecutive sibling splits along `axis` so same-axis splits auto-equalize smoothly.
    pub fn axis_weight(&self, axis: SplitAxis) -> u32 {
        match self {
            SplitNode::Leaf(_) => 1,
            SplitNode::Split {
                axis: node_axis,
                first,
                second,
                ..
            } if *node_axis == axis => first.axis_weight(axis) + second.axis_weight(axis),
            SplitNode::Split { .. } => 1,
        }
    }

    /// Rebalance split ratios proportional to leaf counts along the same axis
    /// (e.g., 3 vertical panes become 33/33/33 instead of 50/25/25; closing panes
    /// immediately redistributes space cleanly across surviving panes).
    pub fn rebalance_same_axis(&mut self) {
        if let SplitNode::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        {
            first.rebalance_same_axis();
            second.rebalance_same_axis();
            let w1 = first.axis_weight(*axis);
            let w2 = second.axis_weight(*axis);
            let total = (w1 + w2).max(1);
            *ratio = ((w1 * 100 + total / 2) / total).clamp(15, 85) as u16;
        }
    }

    /// Split the target leaf in any of the 4 directions (`Left`, `Right`, `Up`, `Down`).
    pub fn split_leaf_dir(
        &mut self,
        target_id: &str,
        new_pane_id: String,
        dir: SplitDirection,
    ) -> bool {
        let changed = self.split_leaf_dir_inner(target_id, new_pane_id, dir);
        if changed {
            self.rebalance_same_axis();
        }
        changed
    }

    fn split_leaf_dir_inner(
        &mut self,
        target_id: &str,
        new_pane_id: String,
        dir: SplitDirection,
    ) -> bool {
        match self {
            SplitNode::Leaf(id) if id == target_id => {
                let old = id.clone();
                let (first, second) = if dir.insert_first() {
                    (SplitNode::Leaf(new_pane_id), SplitNode::Leaf(old))
                } else {
                    (SplitNode::Leaf(old), SplitNode::Leaf(new_pane_id))
                };
                *self = SplitNode::Split {
                    axis: dir.axis(),
                    ratio: 50,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Split { first, second, .. } => {
                first.split_leaf_dir_inner(target_id, new_pane_id.clone(), dir)
                    || second.split_leaf_dir_inner(target_id, new_pane_id, dir)
            }
        }
    }

    /// Wrap the entire root tree with a fresh 50/50 split (ideal for pinning a peer machine pane side-by-side).
    pub fn wrap_root(&mut self, new_pane_id: String, axis: SplitAxis) {
        let old = std::mem::replace(self, SplitNode::Leaf(String::new()));
        *self = SplitNode::Split {
            axis,
            ratio: 50,
            first: Box::new(old),
            second: Box::new(SplitNode::Leaf(new_pane_id)),
        };
        self.rebalance_same_axis();
    }

    /// Remove a leaf, collapsing its parent split to the surviving sibling and rebalancing ratios.
    pub fn remove_leaf(&mut self, target_id: &str) -> bool {
        let removed = self.remove_leaf_inner(target_id);
        if removed {
            self.rebalance_same_axis();
        }
        removed
    }

    fn remove_leaf_inner(&mut self, target_id: &str) -> bool {
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Split { first, second, .. } => {
                if matches!(first.as_ref(), SplitNode::Leaf(id) if id == target_id) {
                    let survivor = std::mem::replace(second.as_mut(), SplitNode::Leaf(String::new()));
                    *self = survivor;
                    return true;
                }
                if matches!(second.as_ref(), SplitNode::Leaf(id) if id == target_id) {
                    let survivor = std::mem::replace(first.as_mut(), SplitNode::Leaf(String::new()));
                    *self = survivor;
                    return true;
                }
                first.remove_leaf_inner(target_id) || second.remove_leaf_inner(target_id)
            }
        }
    }

    /// Adjust the ratio of the nearest ancestor split matching `axis` containing `target_id`.
    pub fn resize_axis(&mut self, target_id: &str, axis: SplitAxis, delta: i16) -> bool {
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Split {
                axis: node_axis,
                ratio,
                first,
                second,
            } => {
                let in_first = first.contains(target_id);
                let in_second = second.contains(target_id);
                if !in_first && !in_second {
                    return false;
                }
                // Try deepest matching split first so inner panes resize intuitively
                if in_first && first.resize_axis(target_id, axis, delta) {
                    return true;
                }
                if in_second && second.resize_axis(target_id, axis, delta) {
                    return true;
                }
                if *node_axis == axis {
                    let signed = if in_first { delta } else { -delta };
                    let next = (*ratio as i16 + signed).clamp(15, 85) as u16;
                    *ratio = next;
                    return true;
                }
                false
            }
        }
    }

    /// Compute exact screen rectangles for every leaf in the split tree.
    #[allow(dead_code)]
    pub fn layout(&self, area: Rect, out: &mut Vec<(String, Rect)>) {
        let mut ignored = Vec::new();
        self.layout_with_dividers(area, out, &mut ignored);
    }

    /// Compute leaf rectangles AND interactive draggable divider hit regions `(path, axis, hit_rect, container)`.
    pub fn layout_with_dividers(
        &self,
        area: Rect,
        out: &mut Vec<(String, Rect)>,
        dividers: &mut Vec<(Vec<bool>, SplitAxis, Rect, Rect)>,
    ) {
        self.layout_inner(area, &mut Vec::new(), out, dividers);
    }

    fn layout_inner(
        &self,
        area: Rect,
        path: &mut Vec<bool>,
        out: &mut Vec<(String, Rect)>,
        dividers: &mut Vec<(Vec<bool>, SplitAxis, Rect, Rect)>,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        match self {
            SplitNode::Leaf(id) => out.push((id.clone(), area)),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => match axis {
                SplitAxis::Vertical => {
                    // Shared 1-column `│` divider between left & right panes (zero double borders!)
                    let avail = area.width.saturating_sub(1);
                    if avail < 2 {
                        first.layout_inner(area, path, out, dividers);
                        return;
                    }
                    let min_side = 4u32.min(avail as u32 / 2).max(1);
                    let w1 = ((avail as u32 * (*ratio as u32) + 50) / 100)
                        .clamp(min_side, (avail as u32).saturating_sub(min_side).max(1))
                        as u16;
                    let seam_x = area.x + w1;
                    let w2 = area.width.saturating_sub(w1 + 1);
                    let r1 = Rect::new(area.x, area.y, w1, area.height);
                    let r2 = Rect::new(seam_x + 1, area.y, w2, area.height);
                    // Exact 1-col seam rect (mouse hit adds ±1 forgiveness; renderer draws crisp shared `│`)
                    dividers.push((
                        path.clone(),
                        SplitAxis::Vertical,
                        Rect::new(seam_x, area.y, 1, area.height),
                        area,
                    ));
                    path.push(false);
                    first.layout_inner(r1, path, out, dividers);
                    path.pop();
                    path.push(true);
                    second.layout_inner(r2, path, out, dividers);
                    path.pop();
                }
                SplitAxis::Horizontal => {
                    // Shared 1-row `─` divider between top & bottom panes (zero double borders!)
                    let avail = area.height.saturating_sub(1);
                    if avail < 2 {
                        first.layout_inner(area, path, out, dividers);
                        return;
                    }
                    let min_side = 2u32.min(avail as u32 / 2).max(1);
                    let h1 = ((avail as u32 * (*ratio as u32) + 50) / 100)
                        .clamp(min_side, (avail as u32).saturating_sub(min_side).max(1))
                        as u16;
                    let seam_y = area.y + h1;
                    let h2 = area.height.saturating_sub(h1 + 1);
                    let r1 = Rect::new(area.x, area.y, area.width, h1);
                    let r2 = Rect::new(area.x, seam_y + 1, area.width, h2);
                    dividers.push((
                        path.clone(),
                        SplitAxis::Horizontal,
                        Rect::new(area.x, seam_y, area.width, 1),
                        area,
                    ));
                    path.push(false);
                    first.layout_inner(r1, path, out, dividers);
                    path.pop();
                    path.push(true);
                    second.layout_inner(r2, path, out, dividers);
                    path.pop();
                }
            },
        }
    }

    /// Directly set the percentage ratio (clamped 15..=85) of the split node at `path`.
    pub fn set_ratio_at_path(&mut self, path: &[bool], new_ratio: u16) -> bool {
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Split {
                ratio,
                first,
                second,
                ..
            } => {
                if let Some((&go_second, rest)) = path.split_first() {
                    if go_second {
                        second.set_ratio_at_path(rest, new_ratio)
                    } else {
                        first.set_ratio_at_path(rest, new_ratio)
                    }
                } else {
                    *ratio = new_ratio.clamp(15, 85);
                    true
                }
            }
        }
    }
}

fn build_balanced_tree(pane_ids: &[String], axis: SplitAxis) -> SplitNode {
    match pane_ids.len() {
        0 => SplitNode::Leaf(String::new()),
        1 => SplitNode::Leaf(pane_ids[0].clone()),
        2 => SplitNode::Split {
            axis,
            ratio: 50,
            first: Box::new(SplitNode::Leaf(pane_ids[0].clone())),
            second: Box::new(SplitNode::Leaf(pane_ids[1].clone())),
        },
        n => {
            let mid = n / 2;
            let next_axis = match axis {
                SplitAxis::Vertical => SplitAxis::Horizontal,
                SplitAxis::Horizontal => SplitAxis::Vertical,
            };
            SplitNode::Split {
                axis,
                ratio: 50,
                first: Box::new(build_balanced_tree(&pane_ids[..mid], next_axis)),
                second: Box::new(build_balanced_tree(&pane_ids[mid..], next_axis)),
            }
        }
    }
}

/// Reconcile a split tree against the authoritative ordered pane IDs from `session.json`.
pub fn reconcile_tree(existing: Option<SplitNode>, pane_ids: &[String]) -> Option<SplitNode> {
    if pane_ids.is_empty() {
        return None;
    }
    let Some(mut tree) = existing else {
        let mut built = build_balanced_tree(pane_ids, SplitAxis::Vertical);
        built.rebalance_same_axis();
        return Some(built);
    };

    // Prune closed panes
    let mut current_leaves = Vec::new();
    tree.leaves(&mut current_leaves);
    for old in current_leaves {
        if !pane_ids.iter().any(|p| p == &old) {
            if matches!(&tree, SplitNode::Leaf(id) if id == &old) {
                return reconcile_tree(None, pane_ids);
            }
            tree.remove_leaf(&old);
        }
    }

    // Append any newly spawned panes not yet in tree
    for pid in pane_ids {
        if !tree.contains(pid) {
            let mut leaves = Vec::new();
            tree.leaves(&mut leaves);
            if let Some(last) = leaves.last().cloned() {
                tree.split_leaf(&last, pid.clone(), SplitAxis::Vertical);
            }
        }
    }

    Some(tree)
}

/// Spatial focus navigation (h/j/k/l or arrows) matching Herdr's neighbor selection.
pub fn find_neighbor(rects: &[(String, Rect)], current_id: &str, dir: FocusDir) -> Option<String> {
    let (_, cur) = rects.iter().find(|(id, _)| id == current_id)?;
    let cx = cur.x as i32 + cur.width as i32 / 2;
    let cy = cur.y as i32 + cur.height as i32 / 2;

    let mut best: Option<(i32, String)> = None;
    for (id, r) in rects {
        if id == current_id {
            continue;
        }
        let rx = r.x as i32 + r.width as i32 / 2;
        let ry = r.y as i32 + r.height as i32 / 2;

        let valid = match dir {
            FocusDir::Left => (r.x + r.width) <= cur.x + 1 && rx < cx,
            FocusDir::Right => r.x + 1 >= (cur.x + cur.width) && rx > cx,
            FocusDir::Up => (r.y + r.height) <= cur.y + 1 && ry < cy,
            FocusDir::Down => r.y + 1 >= (cur.y + cur.height) && ry > cy,
        };
        if !valid {
            continue;
        }
        // Prefer directly overlapping edges along the orthogonal axis
        let overlap = match dir {
            FocusDir::Left | FocusDir::Right => {
                let top = cur.y.max(r.y) as i32;
                let bot = (cur.y + cur.height).min(r.y + r.height) as i32;
                (bot - top).max(0)
            }
            FocusDir::Up | FocusDir::Down => {
                let left = cur.x.max(r.x) as i32;
                let right = (cur.x + cur.width).min(r.x + r.width) as i32;
                (right - left).max(0)
            }
        };
        let primary_dist = match dir {
            FocusDir::Left => (cur.x as i32 - (r.x + r.width) as i32).abs(),
            FocusDir::Right => (r.x as i32 - (cur.x + cur.width) as i32).abs(),
            FocusDir::Up => (cur.y as i32 - (r.y + r.height) as i32).abs(),
            FocusDir::Down => (r.y as i32 - (cur.y + cur.height) as i32).abs(),
        };
        let secondary_dist = match dir {
            FocusDir::Left | FocusDir::Right => (ry - cy).abs(),
            FocusDir::Up | FocusDir::Down => (rx - cx).abs(),
        };
        let overlap_penalty = if overlap > 0 { 0 } else { 1000 };
        let score = overlap_penalty + primary_dist * 10 + secondary_dist;
        if best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, id.clone()));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_resize_and_navigate_match_geometry() {
        let mut tree = SplitNode::Leaf("p1".into());
        assert!(tree.split_leaf("p1", "p2".into(), SplitAxis::Vertical));
        assert!(tree.split_leaf("p2", "p3".into(), SplitAxis::Horizontal));

        let mut rects = Vec::new();
        tree.layout(Rect::new(0, 0, 100, 40), &mut rects);
        assert_eq!(rects.len(), 3);
        assert_eq!(find_neighbor(&rects, "p1", FocusDir::Right).as_deref(), Some("p2"));
        assert_eq!(find_neighbor(&rects, "p2", FocusDir::Down).as_deref(), Some("p3"));
        assert_eq!(find_neighbor(&rects, "p3", FocusDir::Up).as_deref(), Some("p2"));
        assert_eq!(find_neighbor(&rects, "p3", FocusDir::Left).as_deref(), Some("p1"));

        assert!(tree.resize_axis("p1", SplitAxis::Vertical, 10));
        let mut resized = Vec::new();
        tree.layout(Rect::new(0, 0, 100, 40), &mut resized);
        let p1w = resized.iter().find(|(id, _)| id == "p1").unwrap().1.width;
        let p2w = resized.iter().find(|(id, _)| id == "p2").unwrap().1.width;
        // Shared 1-cell `│` seam: p1w + 1 + p2w == 100
        assert_eq!(p1w, 59);
        assert_eq!(p1w + 1 + p2w, 100);

        assert!(tree.remove_leaf("p2"));
        let mut leaves = Vec::new();
        tree.leaves(&mut leaves);
        assert_eq!(leaves, vec!["p1", "p3"]);
    }

    #[test]
    fn four_way_split_directions_and_shared_seams() {
        let mut tree = SplitNode::Leaf("center".into());
        assert!(tree.split_leaf_dir("center", "right".into(), SplitDirection::Right));
        assert!(tree.split_leaf_dir("center", "left".into(), SplitDirection::Left));
        assert!(tree.split_leaf_dir("center", "down".into(), SplitDirection::Down));
        assert!(tree.split_leaf_dir("right", "up".into(), SplitDirection::Up));

        let area = Rect::new(0, 0, 100, 40);
        let mut rects = Vec::new();
        let mut divs = Vec::new();
        tree.layout_with_dividers(area, &mut rects, &mut divs);
        assert_eq!(rects.len(), 5);
        assert_eq!(divs.len(), 4);

        // Verify left is strictly left of center, right is strictly right of center
        let r_left = rects.iter().find(|(id, _)| id == "left").unwrap().1;
        let r_center = rects.iter().find(|(id, _)| id == "center").unwrap().1;
        let r_down = rects.iter().find(|(id, _)| id == "down").unwrap().1;
        let r_up = rects.iter().find(|(id, _)| id == "up").unwrap().1;
        let r_right = rects.iter().find(|(id, _)| id == "right").unwrap().1;

        assert_eq!(r_left.x + r_left.width + 1, r_center.x);
        assert_eq!(r_center.y + r_center.height + 1, r_down.y);
        assert_eq!(r_up.y + r_up.height + 1, r_right.y);
        assert_eq!(find_neighbor(&rects, "center", FocusDir::Left).as_deref(), Some("left"));
        assert_eq!(find_neighbor(&rects, "center", FocusDir::Down).as_deref(), Some("down"));
        assert_eq!(find_neighbor(&rects, "right", FocusDir::Up).as_deref(), Some("up"));
        assert_eq!(find_neighbor(&rects, "up", FocusDir::Down).as_deref(), Some("right"));
    }

    #[test]
    fn opening_and_closing_panes_rebalances_same_axis_widths() {
        let mut tree = SplitNode::Leaf("p1".into());
        assert!(tree.split_leaf_dir("p1", "p2".into(), SplitDirection::Right));
        assert!(tree.split_leaf_dir("p2", "p3".into(), SplitDirection::Right));

        // 3 vertical panes in 122 cols -> 2 seams + 120 cols = 40 / 40 / 40!
        let mut rects = Vec::new();
        tree.layout(Rect::new(0, 0, 122, 30), &mut rects);
        let widths: Vec<u16> = rects.iter().map(|(_, r)| r.width).collect();
        assert_eq!(widths.len(), 3);
        for w in &widths {
            assert!((39..=41).contains(w), "expected ~40 cols per pane, got {widths:?}");
        }

        // Closing p2 should rebalance p1 & p3 to 50/50 (~60 / 61 cols)!
        assert!(tree.remove_leaf("p2"));
        let mut after_close = Vec::new();
        tree.layout(Rect::new(0, 0, 122, 30), &mut after_close);
        assert_eq!(after_close.len(), 2);
        let w1 = after_close[0].1.width;
        let w3 = after_close[1].1.width;
        assert!((w1 as i32 - w3 as i32).abs() <= 1, "expected 50/50 after close, got {w1} vs {w3}");
    }
}
