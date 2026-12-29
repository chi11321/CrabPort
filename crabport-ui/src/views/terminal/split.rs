//! Terminal split-pane layout.
//!
//! Each terminal tab owns a [`SplitTree`] describing how its panes are
//! arranged. A pane is a single [`TerminalView`] entity. The tree is a
//! binary tree of horizontal/vertical splits; each split stores a divider
//! ratio (the fraction of space the *first* child gets, in `[0.05, 0.95]`).
//!
//! ```text
//! ┌──────────┬──────────┐
//! │  pane A  │  pane B  │   SplitDir::Vertical, ratio ~0.5
//! │          │          │   (divider runs vertically; children are side-by-side)
//! └──────────┴──────────┘
//!
//! ┌─────────────────────┐
//! │      pane A         │   SplitDir::Horizontal, ratio ~0.5
//! ├─────────────────────┤   (divider runs horizontally; children are stacked)
//! │      pane B         │
//! └─────────────────────┘
//! ```
//!
//! Naming follows tmux: `SplitDir::Vertical` splits the pane *vertically*
//! (into left/right), `SplitDir::Horizontal` splits it *horizontally* (into
//! top/bottom).
//!
//! The active pane (the one that last received focus) is tracked by id so
//! the toolbar / right-hand panel / keybindings keep operating on the pane
//! the user is interacting with.

/// Which edge of a target pane a dragged tab or new split attaches to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SplitSide {
    Left,
    Right,
    Top,
    Bottom,
}

impl SplitSide {
    /// Underlying split axis (`Left`/`Right` → `Vertical`, `Top`/`Bottom` → `Horizontal`).
    pub fn dir(self) -> SplitDir {
        match self {
            SplitSide::Left | SplitSide::Right => SplitDir::Vertical,
            SplitSide::Top | SplitSide::Bottom => SplitDir::Horizontal,
        }
    }

    /// `true` when the inserted subtree goes into child `a` (before the target pane).
    pub fn insert_first(self) -> bool {
        matches!(self, SplitSide::Left | SplitSide::Top)
    }
}

/// A binary split direction.
///
/// `Vertical` → children laid out left/right (a vertical divider line).
/// `Horizontal` → children laid out top/bottom (a horizontal divider line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDir {
    Vertical,
    Horizontal,
}

impl SplitDir {
    /// The perpendicular direction — used when nesting splits so a
    /// "split right" inside a vertical split becomes a horizontal split.
    pub fn perpendicular(self) -> Self {
        match self {
            SplitDir::Vertical => SplitDir::Horizontal,
            SplitDir::Horizontal => SplitDir::Vertical,
        }
    }
}

/// A node in the split tree. A leaf holds a single terminal pane; a split
/// holds two children plus a divider ratio.
#[derive(Clone, Debug)]
pub enum SplitNode {
    /// A terminal pane. The `u64` is a stable pane id (unique within the
    /// tab), used to key focus + the pane registry.
    Pane(u64),
    /// An interior split.
    Split {
        dir: SplitDir,
        /// Fraction `[0.05, 0.95]` of the total extent assigned to the
        /// first child. The second child gets the remainder.
        ratio: f32,
        a: Box<SplitNode>,
        b: Box<SplitNode>,
    },
}

impl SplitNode {
    /// Recursively collect every pane id under this node.
    pub fn pane_ids(&self) -> Vec<u64> {
        match self {
            SplitNode::Pane(id) => vec![*id],
            SplitNode::Split { a, b, .. } => {
                let mut v = a.pane_ids();
                v.extend(b.pane_ids());
                v
            }
        }
    }

    /// Find the pane id whose [`TerminalView`] matches `target`, if any.
    pub fn find_pane(&self, target: u64) -> bool {
        match self {
            SplitNode::Pane(id) => *id == target,
            SplitNode::Split { a, b, .. } => a.find_pane(target) || b.find_pane(target),
        }
    }

    /// Remove the pane with `id` from the tree, returning the replacement
    /// node. If the pane was one half of a split, the *other* half takes its
    /// place (the split collapses). Returns `None` only when the tree was a
    /// single pane matching `id` (i.e. the tab is now empty).
    pub fn remove_pane(self, id: u64) -> Option<SplitNode> {
        match self {
            SplitNode::Pane(cur) => {
                if cur == id {
                    None
                } else {
                    Some(SplitNode::Pane(cur))
                }
            }
            SplitNode::Split { dir, ratio, a, b } => {
                if a.find_pane(id) {
                    let a = a.remove_pane(id);
                    match a {
                        Some(new_a) => Some(SplitNode::Split {
                            dir,
                            ratio,
                            a: Box::new(new_a),
                            b,
                        }),
                        None => Some(*b),
                    }
                } else if b.find_pane(id) {
                    let b = b.remove_pane(id);
                    match b {
                        Some(new_b) => Some(SplitNode::Split {
                            dir,
                            ratio,
                            a,
                            b: Box::new(new_b),
                        }),
                        None => Some(*a),
                    }
                } else {
                    Some(SplitNode::Split { dir, ratio, a, b })
                }
            }
        }
    }

    /// Replace `target` pane id with `replacement` in place (used when
    /// swapping the active pane after a close).
    pub fn replace_pane(&mut self, target: u64, replacement: u64) {
        match self {
            SplitNode::Pane(id) => {
                if *id == target {
                    *id = replacement;
                }
            }
            SplitNode::Split { a, b, .. } => {
                a.replace_pane(target, replacement);
                b.replace_pane(target, replacement);
            }
        }
    }
}

/// The per-tab split state: the layout tree + which pane is active + sync-input mode.
#[derive(Clone, Debug)]
pub struct SplitTree {
    pub root: SplitNode,
    /// Pane id of the pane that should receive keyboard focus / drive the
    /// toolbar. Updated whenever a pane is clicked or created.
    pub active_pane: u64,
    /// Monotonically incremented whenever panes are structurally rearranged
    /// (moved / removed) so the layout layer can smoothly animate existing
    /// panes from their previous bounds into their new slots.
    pub layout_gen: u64,
    /// Pane most recently moved via [`Self::move_pane`], rendered on top of
    /// shifting siblings during the rearrangement glide.
    pub last_moved_pane: Option<u64>,
    /// When `true`, keyboard / IME / paste input typed into any pane in this
    /// tab is simultaneously broadcast to all sibling panes in this tab.
    pub sync_input: bool,
}

impl SplitTree {
    /// A single-pane tree for an existing pane id.
    pub fn single(pane_id: u64) -> Self {
        Self {
            root: SplitNode::Pane(pane_id),
            active_pane: pane_id,
            layout_gen: 0,
            last_moved_pane: None,
            sync_input: false,
        }
    }

    /// All pane ids in this tree.
    pub fn pane_ids(&self) -> Vec<u64> {
        self.root.pane_ids()
    }

    /// Split the active pane: insert a new pane as the second child of a
    /// fresh split in `dir`. Returns the new pane id so the caller can
    /// create + register its [`TerminalView`].
    ///
    /// The new pane becomes the active pane.
    pub fn split_active(&mut self, dir: SplitDir, new_pane_id: u64) {
        let active = self.active_pane;
        self.split_target(active, dir, new_pane_id);
    }

    /// Split a specific pane (`target_pane`) in `dir`, splicing `new_pane_id`
    /// as the second child of the fresh split. Falls back to `active_pane` if
    /// `target_pane` is not found in the tree.
    pub fn split_target(&mut self, target_pane: u64, dir: SplitDir, new_pane_id: u64) {
        self.splice_subtree(target_pane, dir, SplitNode::Pane(new_pane_id), new_pane_id);
    }

    /// Splice an entire [`SplitNode`] subtree (single pane or merged multi-pane
    /// tab) onto `target_pane` in `dir`, making `focus_pane` active and
    /// recording enter slide directions for every newly inserted pane.
    pub fn splice_subtree(
        &mut self,
        target_pane: u64,
        dir: SplitDir,
        subtree: SplitNode,
        focus_pane: u64,
    ) {
        let side = match dir {
            SplitDir::Vertical => SplitSide::Right,
            SplitDir::Horizontal => SplitSide::Bottom,
        };
        self.splice_subtree_at(target_pane, side, subtree, focus_pane);
    }

    /// Splice `subtree` onto a specific edge (`Left` / `Right` / `Top` / `Bottom`)
    /// of `target_pane`, making `focus_pane` active and recording enter slide
    /// directions for every newly inserted pane.
    pub fn splice_subtree_at(
        &mut self,
        target_pane: u64,
        side: SplitSide,
        subtree: SplitNode,
        focus_pane: u64,
    ) {
        let target = if self.root.find_pane(target_pane) {
            target_pane
        } else {
            self.active_pane
        };
        let old_leaf = std::mem::replace(&mut self.root, SplitNode::Pane(focus_pane));
        self.root = splice_node(old_leaf, target, side, subtree);
        self.active_pane = focus_pane;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.last_moved_pane = None;
    }

    /// Move an existing pane (`source_pane`) from its current position in this
    /// tree onto `side` (`Left` / `Right` / `Top` / `Bottom`) of `target_pane`.
    /// Returns `true` if the tree was rearranged.
    pub fn move_pane(&mut self, source_pane: u64, target_pane: u64, side: SplitSide) -> bool {
        if source_pane == target_pane
            || !self.root.find_pane(source_pane)
            || !self.root.find_pane(target_pane)
        {
            return false;
        }
        let old_root = std::mem::replace(&mut self.root, SplitNode::Pane(target_pane));
        let Some(without_source) = old_root.remove_pane(source_pane) else {
            self.root = SplitNode::Pane(source_pane);
            return false;
        };
        self.root = splice_node(
            without_source,
            target_pane,
            side,
            SplitNode::Pane(source_pane),
        );
        self.active_pane = source_pane;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.last_moved_pane = Some(source_pane);
        true
    }

    /// Remove a pane. If the tree becomes empty, returns `None` (caller
    /// closes the tab). Otherwise updates `active_pane` if the removed pane
    /// was active (falls back to the first remaining pane).
    pub fn remove_pane(mut self, id: u64) -> Option<SplitTree> {
        let remaining = self
            .root
            .clone()
            .pane_ids()
            .into_iter()
            .filter(|p| *p != id)
            .collect::<Vec<_>>();
        if remaining.is_empty() {
            return None;
        }
        self.root = self
            .root
            .remove_pane(id)
            .unwrap_or(SplitNode::Pane(remaining[0]));
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.last_moved_pane = None;
        if remaining.len() <= 1 {
            self.sync_input = false;
        }
        if self.active_pane == id {
            self.active_pane = remaining[0];
        }
        Some(self)
    }

    /// Set the ratio on the split that contains `pane_id` as one of its
    /// *immediate* children — used while dragging a divider. Walks the tree
    /// to find the parent split of `pane_id` and updates its ratio.
    pub fn set_ratio_for_child(&mut self, pane_id: u64, ratio: f32) {
        let ratio = ratio.clamp(0.05, 0.95);
        set_ratio_for_child(&mut self.root, pane_id, ratio);
    }

    /// Update the divider ratio on the interior [`SplitNode::Split`] located at
    /// binary tree path `split_path` (`1` = root, `path << 1` = child `a`,
    /// `(path << 1) | 1` = child `b`). Returns `true` if a split existed there.
    pub fn set_ratio_at_path(&mut self, split_path: u64, ratio: f32) -> bool {
        if split_path == 0 {
            return false;
        }
        let ratio = ratio.clamp(MIN_RATIO, 1.0 - MIN_RATIO);
        let depth = 63 - split_path.leading_zeros();
        let mut cursor = &mut self.root;
        for shift in (0..depth).rev() {
            let go_right = ((split_path >> shift) & 1) != 0;
            match cursor {
                SplitNode::Split { a, b, .. } => {
                    cursor = if go_right { b.as_mut() } else { a.as_mut() };
                }
                SplitNode::Pane(_) => return false,
            }
        }
        if let SplitNode::Split { ratio: r, .. } = cursor {
            *r = ratio;
            true
        } else {
            false
        }
    }
}

/// Replace the `target` Pane node inside `tree` with a `Split` placing
/// `subtree` on `side` (`Left`/`Top` puts `subtree` in `a`, `Right`/`Bottom`
/// puts `subtree` in `b`). Returns the rebuilt tree.
fn splice_node(tree: SplitNode, target: u64, side: SplitSide, subtree: SplitNode) -> SplitNode {
    match tree {
        SplitNode::Pane(id) => {
            if id == target {
                let (a, b) = if side.insert_first() {
                    (subtree, SplitNode::Pane(target))
                } else {
                    (SplitNode::Pane(target), subtree)
                };
                SplitNode::Split {
                    dir: side.dir(),
                    ratio: 0.5,
                    a: Box::new(a),
                    b: Box::new(b),
                }
            } else {
                SplitNode::Pane(id)
            }
        }
        SplitNode::Split {
            dir: d,
            ratio,
            a,
            b,
        } => {
            if a.find_pane(target) {
                SplitNode::Split {
                    dir: d,
                    ratio,
                    a: Box::new(splice_node(*a, target, side, subtree)),
                    b,
                }
            } else if b.find_pane(target) {
                SplitNode::Split {
                    dir: d,
                    ratio,
                    a,
                    b: Box::new(splice_node(*b, target, side, subtree)),
                }
            } else {
                SplitNode::Split {
                    dir: d,
                    ratio,
                    a,
                    b,
                }
            }
        }
    }
}

fn set_ratio_for_child(node: &mut SplitNode, pane_id: u64, ratio: f32) {
    match node {
        SplitNode::Pane(_) => {}
        SplitNode::Split { a, b, ratio: r, .. } => {
            let a_is_leaf_pane = matches!(a.as_ref(), SplitNode::Pane(_));
            let b_is_leaf_pane = matches!(b.as_ref(), SplitNode::Pane(_));
            // If either immediate child is the target pane, this is the
            // split whose divider the user is dragging.
            if a_is_leaf_pane && a.find_pane(pane_id) {
                *r = ratio;
                return;
            }
            if b_is_leaf_pane && b.find_pane(pane_id) {
                // `ratio` is the first child's share; the divider position is
                // the same conceptually, so store it directly.
                *r = ratio;
                return;
            }
            set_ratio_for_child(a, pane_id, ratio);
            set_ratio_for_child(b, pane_id, ratio);
        }
    }
}

/// Divider drag hit-test half-width in pixels (the grabbable band around the
/// divider line).
pub const DIVIDER_HIT: f32 = 4.0;
/// Minimum ratio a child can be squeezed to (keeps panes usable).
pub const MIN_RATIO: f32 = 0.05;

/// State held while the user is dragging a split divider.
#[derive(Clone, Debug)]
pub struct SplitDrag {
    /// Tab the dragged divider belongs to.
    pub tab_id: u64,
    /// Pane id of the first child of the split being resized (identifies
    /// which split in the tree this drag controls).
    pub pane_id: u64,
    /// Split direction (determines which axis the cursor maps to).
    pub dir: SplitDir,
    /// Pixel origin + extent of the split container, captured at drag start
    /// so we can convert the cursor position into a `[0,1]` ratio.
    pub origin: f32,
    pub extent: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_subtree_preserves_nested_panes_and_sets_focus() {
        let mut target = SplitTree::single(1);
        let mut source = SplitTree::single(2);
        source.split_target(2, SplitDir::Horizontal, 3);

        target.splice_subtree(1, SplitDir::Vertical, source.root, 3);

        assert_eq!(target.pane_ids(), vec![1, 2, 3]);
        assert_eq!(target.active_pane, 3);
        assert!(target.layout_gen > 0);
    }

    #[test]
    fn splice_subtree_at_left_and_top_places_new_subtree_first() {
        let mut target = SplitTree::single(1);
        target.splice_subtree_at(1, SplitSide::Left, SplitNode::Pane(2), 2);
        assert_eq!(target.pane_ids(), vec![2, 1]);

        target.splice_subtree_at(1, SplitSide::Top, SplitNode::Pane(3), 3);
        assert_eq!(target.pane_ids(), vec![2, 3, 1]);
    }

    #[test]
    fn move_pane_rearranges_to_requested_edge() {
        let mut tree = SplitTree::single(1);
        tree.split_target(1, SplitDir::Vertical, 2);
        tree.split_target(2, SplitDir::Horizontal, 3);
        assert_eq!(tree.pane_ids(), vec![1, 2, 3]);

        // Move pane 3 to the Left of pane 1.
        let gen_before = tree.layout_gen;
        assert!(tree.move_pane(3, 1, SplitSide::Left));
        assert_eq!(tree.pane_ids(), vec![3, 1, 2]);
        assert_eq!(tree.active_pane, 3);
        assert_eq!(tree.layout_gen, gen_before + 1);
        assert_eq!(tree.last_moved_pane, Some(3));

        // Moving onto itself is a no-op.
        assert!(!tree.move_pane(3, 3, SplitSide::Bottom));
    }

    #[test]
    fn remove_pane_resets_sync_input_when_collapsing_to_single_pane() {
        let mut tree = SplitTree::single(10);
        tree.split_target(10, SplitDir::Vertical, 20);
        tree.sync_input = true;

        let collapsed = tree.remove_pane(20).expect("one pane left");
        assert_eq!(collapsed.pane_ids(), vec![10]);
        assert!(!collapsed.sync_input);
        assert_eq!(collapsed.active_pane, 10);
    }

    #[test]
    fn set_ratio_at_path_updates_nested_split_nodes_precisely() {
        let mut tree = SplitTree::single(1);
        tree.split_target(1, SplitDir::Vertical, 2); // root (path = 1): Split(1, 2)
        tree.split_target(2, SplitDir::Horizontal, 3); // path = 3 (0b11): Split(2, 3)

        assert!(tree.set_ratio_at_path(1, 0.72));
        assert!(tree.set_ratio_at_path(3, 0.30));
        assert!(!tree.set_ratio_at_path(2, 0.40)); // leaf pane 1 -> false

        match &tree.root {
            SplitNode::Split { ratio, b, .. } => {
                assert!((*ratio - 0.72).abs() < 1e-4);
                match b.as_ref() {
                    SplitNode::Split { ratio: inner, .. } => {
                        assert!((*inner - 0.30).abs() < 1e-4);
                    }
                    _ => panic!("expected inner split at path 3"),
                }
            }
            _ => panic!("expected root split"),
        }
    }
}
