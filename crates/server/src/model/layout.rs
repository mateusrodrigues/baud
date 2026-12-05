//! Window layouts as split trees.
//!
//! A layout is a binary tree. Leaves are blocks; inner nodes are splits that
//! divide their area in two along one axis. Because a split always has
//! exactly two children there are no empty or single-child splits by
//! construction, and closing a block hands its whole area to its sibling.
//!
//! Each split stores one ratio, the share of its area given to the first
//! child (left or top). Ratios stay within [`MIN_RATIO`, `1 - MIN_RATIO`].

use std::fmt;

use serde::{Deserialize, Serialize};

use super::id::BlockId;

/// The smallest share of a split either side can have.
pub const MIN_RATIO: f64 = 0.05;

/// How a split divides its area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// Children side by side: first on the left, second on the right.
    Horizontal,
    /// Children stacked: first on top, second below.
    Vertical,
}

/// A direction on screen, for splitting, resizing and moving focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    /// The orientation of a split whose children lie along this direction.
    pub fn orientation(self) -> Orientation {
        match self {
            Self::Left | Self::Right => Orientation::Horizontal,
            Self::Up | Self::Down => Orientation::Vertical,
        }
    }

    /// True for right and down, the direction from a split's first child
    /// towards its second.
    fn is_forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

/// A node of the split tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Node {
    Block(BlockId),
    Split(Split),
}

/// An inner node: two children sharing an area.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Split {
    orientation: Orientation,
    ratio: f64,
    first: Box<Node>,
    second: Box<Node>,
}

impl Split {
    pub fn orientation(&self) -> Orientation {
        self.orientation
    }

    /// The share of the area given to [`first`](Self::first).
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The left or top child.
    pub fn first(&self) -> &Node {
        &self.first
    }

    /// The right or bottom child.
    pub fn second(&self) -> &Node {
        &self.second
    }

    fn child(&self, side: Side) -> &Node {
        match side {
            Side::First => &self.first,
            Side::Second => &self.second,
        }
    }

    fn child_mut(&mut self, side: Side) -> &mut Node {
        match side {
            Side::First => &mut self.first,
            Side::Second => &mut self.second,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    First,
    Second,
}

impl Node {
    fn for_each_block(&self, f: &mut impl FnMut(BlockId)) {
        match self {
            Self::Block(id) => f(*id),
            Self::Split(s) => {
                s.first.for_each_block(f);
                s.second.for_each_block(f);
            }
        }
    }

    fn for_each_block_mut(&mut self, f: &mut impl FnMut(&mut BlockId)) {
        match self {
            Self::Block(id) => f(id),
            Self::Split(s) => {
                s.first.for_each_block_mut(f);
                s.second.for_each_block_mut(f);
            }
        }
    }

    fn edge_block(&self, side: Side) -> BlockId {
        match self {
            Self::Block(id) => *id,
            Self::Split(s) => s.child(side).edge_block(side),
        }
    }

    /// The sides taken from the root to reach `block`.
    fn path_to(&self, block: BlockId) -> Option<Vec<Side>> {
        fn walk(node: &Node, block: BlockId, path: &mut Vec<Side>) -> bool {
            match node {
                Node::Block(id) => *id == block,
                Node::Split(s) => {
                    for side in [Side::First, Side::Second] {
                        path.push(side);
                        if walk(s.child(side), block, path) {
                            return true;
                        }
                        path.pop();
                    }
                    false
                }
            }
        }
        let mut path = Vec::new();
        walk(self, block, &mut path).then_some(path)
    }

    fn at_mut(&mut self, path: &[Side]) -> &mut Node {
        path.iter().fold(self, |node, &side| match node {
            Node::Split(s) => s.child_mut(side),
            Node::Block(_) => unreachable!("path runs past a leaf"),
        })
    }

    fn at(&self, path: &[Side]) -> &Node {
        path.iter().fold(self, |node, &side| match node {
            Node::Split(s) => s.child(side),
            Node::Block(_) => unreachable!("path runs past a leaf"),
        })
    }
}

/// A rectangle in layout coordinates, where the whole window is the unit
/// square with the origin at the top left.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    const UNIT: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    fn divide(self, orientation: Orientation, ratio: f64) -> (Rect, Rect) {
        match orientation {
            Orientation::Horizontal => {
                let w = self.width * ratio;
                (
                    Rect { width: w, ..self },
                    Rect {
                        x: self.x + w,
                        width: self.width - w,
                        ..self
                    },
                )
            }
            Orientation::Vertical => {
                let h = self.height * ratio;
                (
                    Rect { height: h, ..self },
                    Rect {
                        y: self.y + h,
                        height: self.height - h,
                        ..self
                    },
                )
            }
        }
    }
}

/// Why a layout operation failed.
#[derive(Clone, Debug, PartialEq)]
pub enum LayoutError {
    /// The block isn't in this layout.
    NotFound(BlockId),
    /// The block is already in this layout.
    Duplicate(BlockId),
    /// The operation needs two different blocks.
    SameBlock(BlockId),
    /// The last block can't be removed; close the window instead.
    LastBlock(BlockId),
    /// The block has no edge on that side that a split could move.
    NoDivider(BlockId, Direction),
    /// A ratio is not a finite number in [`MIN_RATIO`, `1 - MIN_RATIO`].
    BadRatio(f64),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(b) => write!(f, "{b} is not in this layout"),
            Self::Duplicate(b) => write!(f, "{b} is already in this layout"),
            Self::SameBlock(b) => write!(f, "{b} given twice"),
            Self::LastBlock(b) => write!(f, "{b} is the only block in its window"),
            Self::NoDivider(b, d) => write!(f, "{b} has no divider to its {d:?}"),
            Self::BadRatio(r) => write!(
                f,
                "split ratio {r} is outside [{MIN_RATIO}, {}]",
                1.0 - MIN_RATIO
            ),
        }
    }
}

impl std::error::Error for LayoutError {}

/// A window's split tree. Always holds at least one block, and never the same
/// block twice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Node", into = "Node")]
pub struct Layout {
    root: Node,
}

impl From<Layout> for Node {
    fn from(layout: Layout) -> Self {
        layout.root
    }
}

impl TryFrom<Node> for Layout {
    type Error = LayoutError;

    fn try_from(root: Node) -> Result<Self, Self::Error> {
        let layout = Self { root };
        layout.validate()?;
        Ok(layout)
    }
}

impl Layout {
    /// A layout holding one block.
    pub fn new(block: BlockId) -> Self {
        Self {
            root: Node::Block(block),
        }
    }

    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The blocks in reading order (left to right, top to bottom, depth
    /// first).
    pub fn blocks(&self) -> Vec<BlockId> {
        let mut out = Vec::new();
        self.root.for_each_block(&mut |b| out.push(b));
        out
    }

    pub fn len(&self) -> usize {
        let mut n = 0;
        self.root.for_each_block(&mut |_| n += 1);
        n
    }

    /// Always false: a layout holds at least one block.
    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn contains(&self, block: BlockId) -> bool {
        self.root.path_to(block).is_some()
    }

    /// Splits `target`'s area in half and puts `new` on the `direction` side.
    pub fn split(
        &mut self,
        target: BlockId,
        direction: Direction,
        new: BlockId,
    ) -> Result<(), LayoutError> {
        if self.contains(new) {
            return Err(LayoutError::Duplicate(new));
        }
        let path = self
            .root
            .path_to(target)
            .ok_or(LayoutError::NotFound(target))?;
        let leaf = self.root.at_mut(&path);
        let (first, second) = if direction.is_forward() {
            (target, new)
        } else {
            (new, target)
        };
        *leaf = Node::Split(Split {
            orientation: direction.orientation(),
            ratio: 0.5,
            first: Box::new(Node::Block(first)),
            second: Box::new(Node::Block(second)),
        });
        Ok(())
    }

    /// Removes `block`; its sibling takes the whole area of their split.
    /// Returns the block next to where `block` was, the natural one to focus.
    pub fn remove(&mut self, block: BlockId) -> Result<BlockId, LayoutError> {
        let path = self
            .root
            .path_to(block)
            .ok_or(LayoutError::NotFound(block))?;
        let Some((&side, parent_path)) = path.split_last() else {
            return Err(LayoutError::LastBlock(block));
        };
        let parent = self.root.at_mut(parent_path);
        let Node::Split(split) = std::mem::replace(parent, Node::Block(block)) else {
            unreachable!("parent of a leaf is a split");
        };
        let (sibling, heir_side) = match side {
            Side::First => (split.second, Side::First),
            Side::Second => (split.first, Side::Second),
        };
        let heir = sibling.edge_block(heir_side);
        *parent = *sibling;
        Ok(heir)
    }

    /// Puts `new` where `old` is.
    pub fn replace(&mut self, old: BlockId, new: BlockId) -> Result<(), LayoutError> {
        if old == new {
            return Ok(());
        }
        if self.contains(new) {
            return Err(LayoutError::Duplicate(new));
        }
        let path = self.root.path_to(old).ok_or(LayoutError::NotFound(old))?;
        *self.root.at_mut(&path) = Node::Block(new);
        Ok(())
    }

    /// Swaps the places of two blocks.
    pub fn swap(&mut self, a: BlockId, b: BlockId) -> Result<(), LayoutError> {
        if a == b {
            return Err(LayoutError::SameBlock(a));
        }
        for id in [a, b] {
            if !self.contains(id) {
                return Err(LayoutError::NotFound(id));
            }
        }
        self.root.for_each_block_mut(&mut |id| {
            if *id == a {
                *id = b;
            } else if *id == b {
                *id = a;
            }
        });
        Ok(())
    }

    /// Grows `block` towards `direction` by `delta`, a fraction of the
    /// enclosing split's extent (negative shrinks it). Moves the nearest
    /// divider on that side of the block. Returns the split's new ratio,
    /// clamped to the allowed range.
    pub fn resize(
        &mut self,
        block: BlockId,
        direction: Direction,
        delta: f64,
    ) -> Result<f64, LayoutError> {
        if !delta.is_finite() {
            return Err(LayoutError::BadRatio(delta));
        }
        let split = self.divider_mut(block, direction)?;
        let delta = if direction.is_forward() {
            delta
        } else {
            -delta
        };
        split.ratio = clamp_ratio(split.ratio + delta);
        Ok(split.ratio)
    }

    /// Sets the ratio of the split whose divider is on `block`'s `direction`
    /// side, as a client does when the user drags that divider. The ratio is
    /// the first child's share and is clamped to the allowed range.
    pub fn set_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        ratio: f64,
    ) -> Result<f64, LayoutError> {
        if !ratio.is_finite() {
            return Err(LayoutError::BadRatio(ratio));
        }
        let split = self.divider_mut(block, direction)?;
        split.ratio = clamp_ratio(ratio);
        Ok(split.ratio)
    }

    /// The deepest split that has `block` on one side and its divider on the
    /// `direction` side of `block`.
    fn divider_mut(
        &mut self,
        block: BlockId,
        direction: Direction,
    ) -> Result<&mut Split, LayoutError> {
        let (path, depth) = self.divider_path(block, direction)?;
        let depth = depth.ok_or(LayoutError::NoDivider(block, direction))?;
        match self.root.at_mut(&path[..depth]) {
            Node::Split(s) => Ok(s),
            Node::Block(_) => unreachable!("found a split at this depth"),
        }
    }

    /// The path to `block`, and the depth of the deepest split on it that
    /// has `block` on one side and its divider on the `direction` side of
    /// `block`, if there is one. Every deeper split with that orientation has
    /// `block` on its other side, so `block` touches that divider.
    fn divider_path(
        &self,
        block: BlockId,
        direction: Direction,
    ) -> Result<(Vec<Side>, Option<usize>), LayoutError> {
        let path = self
            .root
            .path_to(block)
            .ok_or(LayoutError::NotFound(block))?;
        let wanted_side = if direction.is_forward() {
            Side::First
        } else {
            Side::Second
        };
        let depth = (0..path.len()).rev().find(|&i| {
            path[i] == wanted_side
                && matches!(self.root.at(&path[..i]),
                    Node::Split(s) if s.orientation == direction.orientation())
        });
        Ok((path, depth))
    }

    /// Every block with its area, in reading order.
    pub fn rects(&self) -> Vec<(BlockId, Rect)> {
        fn walk(node: &Node, rect: Rect, out: &mut Vec<(BlockId, Rect)>) {
            match node {
                Node::Block(id) => out.push((*id, rect)),
                Node::Split(s) => {
                    let (a, b) = rect.divide(s.orientation, s.ratio);
                    walk(&s.first, a, out);
                    walk(&s.second, b, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, Rect::UNIT, &mut out);
        out
    }

    /// The block across `block`'s edge on the `direction` side, if any.
    ///
    /// Of the blocks touching that edge, picks the one sharing the longest
    /// stretch of it, then the top- or left-most.
    pub fn neighbor(
        &self,
        block: BlockId,
        direction: Direction,
    ) -> Result<Option<BlockId>, LayoutError> {
        // The edge to cross is the divider of the deepest split that has
        // `block` on its near side, so adjacency comes from the tree and
        // never from comparing coordinates.
        let (path, depth) = self.divider_path(block, direction)?;
        let Some(depth) = depth else {
            return Ok(None);
        };
        let Node::Split(split) = self.root.at(&path[..depth]) else {
            unreachable!("found a split at this depth");
        };
        let near = path[depth];
        let across = match near {
            Side::First => Side::Second,
            Side::Second => Side::First,
        };

        // Spans along the divider.
        let along = direction.orientation();
        let (mut from, mut divider_span) = (Span::UNIT, Span::UNIT);
        for (i, &side) in path.iter().enumerate() {
            if i == depth {
                divider_span = from;
            }
            from = from.narrow(self.root.at(&path[..i]), along, side);
        }

        // Blocks on the far side that touch the divider, in reading order,
        // which along a divider is top to bottom or left to right.
        let mut touching = Vec::new();
        touching_edge(
            split.child(across),
            along,
            near,
            divider_span,
            &mut touching,
        );
        let overlaps: Vec<(BlockId, f64)> = touching
            .iter()
            .map(|&(id, span)| (id, from.overlap(span)))
            .filter(|&(_, overlap)| overlap > 0.0)
            .collect();
        let longest = overlaps.iter().map(|&(_, o)| o).fold(0.0, f64::max);
        // Overlaps that differ by no more than rounding are a tie, which
        // goes to the first in reading order.
        if let Some(&(id, _)) = overlaps.iter().find(|&&(_, o)| o >= longest * (1.0 - TIE)) {
            return Ok(Some(id));
        }
        // The touching blocks tile the whole divider, `block`'s edge
        // included, so one is always across. Only when `block` is too small
        // for any overlap to register is there none; take the one where its
        // edge starts.
        Ok(touching
            .iter()
            .rev()
            .find(|(_, span)| span.start <= from.start)
            .or(touching.first())
            .map(|&(id, _)| id))
    }

    /// Checks the invariants: ratios in range, no block twice.
    pub fn validate(&self) -> Result<(), LayoutError> {
        fn ratios(node: &Node) -> Result<(), LayoutError> {
            if let Node::Split(s) = node {
                if !(s.ratio.is_finite() && (MIN_RATIO..=1.0 - MIN_RATIO).contains(&s.ratio)) {
                    return Err(LayoutError::BadRatio(s.ratio));
                }
                ratios(&s.first)?;
                ratios(&s.second)?;
            }
            Ok(())
        }
        ratios(&self.root)?;
        let mut seen = std::collections::HashSet::new();
        let mut dup = None;
        self.root.for_each_block(&mut |b| {
            if !seen.insert(b) {
                dup.get_or_insert(b);
            }
        });
        match dup {
            Some(b) => Err(LayoutError::Duplicate(b)),
            None => Ok(()),
        }
    }
}

fn clamp_ratio(r: f64) -> f64 {
    r.clamp(MIN_RATIO, 1.0 - MIN_RATIO)
}

/// Overlaps within this share of the longest one count as equal.
const TIE: f64 = 1e-9;

/// A stretch along a divider, as a start and a length rather than two ends:
/// the length of a small span far from the origin stays exact enough to
/// compare, where its two ends would round to the same number.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: f64,
    len: f64,
}

impl Span {
    const UNIT: Span = Span {
        start: 0.0,
        len: 1.0,
    };

    /// The part of this span, which `node` covers, that `side` of `node`
    /// covers along a divider with `along` orientation. Only splits across
    /// that divider (of the other orientation) narrow it.
    fn narrow(self, node: &Node, along: Orientation, side: Side) -> Span {
        match node {
            Node::Split(s) if s.orientation != along => {
                let first = self.len * s.ratio;
                match side {
                    Side::First => Span {
                        start: self.start,
                        len: first,
                    },
                    Side::Second => Span {
                        start: self.start + first,
                        len: self.len * (1.0 - s.ratio),
                    },
                }
            }
            _ => self,
        }
    }

    /// The length the two spans share, or zero or less if none. Written as
    /// the shortest of the two lengths and the two cross distances, with
    /// starts subtracted before lengths are added, so a short span's length
    /// survives however far it is from the origin.
    fn overlap(self, other: Span) -> f64 {
        let gap = self.start - other.start;
        self.len
            .min(other.len)
            .min(gap + self.len)
            .min(other.len - gap)
    }
}

/// The blocks of `node` on its `edge` side for a divider with `along`
/// orientation, with their spans along it, in reading order.
fn touching_edge(
    node: &Node,
    along: Orientation,
    edge: Side,
    span: Span,
    out: &mut Vec<(BlockId, Span)>,
) {
    match node {
        Node::Block(id) => out.push((*id, span)),
        Node::Split(s) if s.orientation == along => {
            touching_edge(s.child(edge), along, edge, span, out);
        }
        Node::Split(s) => {
            for side in [Side::First, Side::Second] {
                let part = span.narrow(node, along, side);
                touching_edge(s.child(side), along, edge, part, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<const N: usize>() -> [BlockId; N] {
        std::array::from_fn(|_| BlockId::new())
    }

    fn rect_of(layout: &Layout, b: BlockId) -> Rect {
        layout
            .rects()
            .into_iter()
            .find(|(id, _)| *id == b)
            .unwrap()
            .1
    }

    /// a | b, with c below b.
    fn three() -> (Layout, [BlockId; 3]) {
        let [a, b, c] = ids();
        let mut l = Layout::new(a);
        l.split(a, Direction::Right, b).unwrap();
        l.split(b, Direction::Down, c).unwrap();
        (l, [a, b, c])
    }

    #[test]
    fn split_places_new_block_on_the_given_side() {
        let [a, b, c] = ids();
        let mut l = Layout::new(a);
        l.split(a, Direction::Left, b).unwrap();
        assert_eq!(l.blocks(), vec![b, a]);
        l.split(a, Direction::Up, c).unwrap();
        assert_eq!(l.blocks(), vec![b, c, a]);
        let ra = rect_of(&l, a);
        assert_eq!((ra.x, ra.y, ra.width, ra.height), (0.5, 0.5, 0.5, 0.5));
    }

    #[test]
    fn split_rejects_unknown_target_and_duplicates() {
        let (mut l, [a, b, _]) = three();
        let x = BlockId::new();
        assert_eq!(
            l.split(x, Direction::Right, BlockId::new()),
            Err(LayoutError::NotFound(x))
        );
        assert_eq!(
            l.split(a, Direction::Right, b),
            Err(LayoutError::Duplicate(b))
        );
    }

    #[test]
    fn remove_gives_area_to_sibling() {
        let (mut l, [a, b, c]) = three();
        assert_eq!(l.remove(b), Ok(c));
        assert_eq!(l.blocks(), vec![a, c]);
        assert_eq!(rect_of(&l, c).width, 0.5);
        assert_eq!(rect_of(&l, c).height, 1.0);
        assert_eq!(l.remove(a), Ok(c));
        assert_eq!(l.root(), &Node::Block(c));
        assert_eq!(l.remove(c), Err(LayoutError::LastBlock(c)));
    }

    #[test]
    fn remove_picks_the_adjacent_block_of_the_sibling_subtree() {
        let (mut l, [a, b, _]) = three();
        // a's sibling is the b/c column; b is its top-left block.
        assert_eq!(l.remove(a), Ok(b));
    }

    #[test]
    fn swap_and_replace() {
        let (mut l, [a, b, c]) = three();
        l.swap(a, c).unwrap();
        assert_eq!(l.blocks(), vec![c, b, a]);
        assert_eq!(l.swap(a, a), Err(LayoutError::SameBlock(a)));
        let d = BlockId::new();
        l.replace(b, d).unwrap();
        assert_eq!(l.blocks(), vec![c, d, a]);
        assert_eq!(l.replace(d, a), Err(LayoutError::Duplicate(a)));
    }

    #[test]
    fn resize_moves_the_nearest_matching_divider() {
        let (mut l, [a, b, c]) = three();
        // a has a divider on its right (the root split).
        assert_eq!(l.resize(a, Direction::Right, 0.1), Ok(0.6));
        assert_eq!(rect_of(&l, a).width, 0.6);
        // c grows left by moving the same divider.
        let r = l.resize(c, Direction::Left, 0.2).unwrap();
        assert!((r - 0.4).abs() < 1e-12);
        // b grows down via the inner split.
        assert_eq!(l.resize(b, Direction::Down, 0.25), Ok(0.75));
        // a has no divider on its left, c none below.
        assert_eq!(
            l.resize(a, Direction::Left, 0.1),
            Err(LayoutError::NoDivider(a, Direction::Left))
        );
        assert_eq!(
            l.resize(c, Direction::Down, 0.1),
            Err(LayoutError::NoDivider(c, Direction::Down))
        );
        // Clamped.
        assert_eq!(l.resize(a, Direction::Right, 5.0), Ok(1.0 - MIN_RATIO));
        assert_eq!(l.set_divider(a, Direction::Right, -1.0), Ok(MIN_RATIO));
        assert!(matches!(
            l.resize(a, Direction::Right, f64::NAN),
            Err(LayoutError::BadRatio(_))
        ));
        l.validate().unwrap();
    }

    #[test]
    fn neighbors_follow_geometry() {
        let (l, [a, b, c]) = three();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(b)));
        assert_eq!(l.neighbor(b, Direction::Left), Ok(Some(a)));
        assert_eq!(l.neighbor(c, Direction::Left), Ok(Some(a)));
        assert_eq!(l.neighbor(b, Direction::Down), Ok(Some(c)));
        assert_eq!(l.neighbor(c, Direction::Up), Ok(Some(b)));
        assert_eq!(l.neighbor(a, Direction::Left), Ok(None));
        assert_eq!(l.neighbor(a, Direction::Up), Ok(None));
        assert_eq!(l.neighbor(b, Direction::Right), Ok(None));
    }

    #[test]
    fn neighbor_prefers_longest_shared_edge() {
        let (mut l, [a, b, c]) = three();
        // Make c the taller of the two on the right.
        l.set_divider(b, Direction::Down, 0.3).unwrap();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(c)));
        // Equal overlap picks the top one.
        l.set_divider(b, Direction::Down, 0.5).unwrap();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(b)));
    }

    #[test]
    fn neighbor_ties_survive_rounding() {
        // From the review: the two right-hand blocks are both 0.35 high, but
        // their overlaps with `a` round differently.
        let [top, a, b, c] = ids();
        let mut l = Layout::new(top);
        l.split(top, Direction::Down, a).unwrap();
        l.set_divider(top, Direction::Down, 0.3).unwrap();
        l.split(a, Direction::Right, b).unwrap();
        l.split(b, Direction::Down, c).unwrap();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(b)));
        assert_eq!(l.neighbor(b, Direction::Left), Ok(Some(a)));
        assert_eq!(l.neighbor(c, Direction::Left), Ok(Some(a)));
    }

    #[test]
    fn neighbor_in_deeply_nested_layouts() {
        // Eight splits at the minimum ratio leave `first` 0.05^8 wide; moving
        // left from it must not land on a block to its right.
        let [first, rest @ ..] = ids::<9>();
        let mut l = Layout::new(first);
        for &b in &rest {
            l.split(first, Direction::Right, b).unwrap();
            l.set_divider(first, Direction::Right, 0.0).unwrap();
        }
        let width = l.rects()[0].1.width;
        assert!(width < 1e-9, "{width}");
        assert_eq!(l.neighbor(first, Direction::Left), Ok(None));
        assert_eq!(l.neighbor(first, Direction::Right), Ok(Some(rest[7])));
        assert_eq!(l.neighbor(rest[7], Direction::Left), Ok(Some(first)));
        assert_eq!(l.neighbor(rest[0], Direction::Right), Ok(None));

        // Seven splits leave `top` 0.05^7 high, sharing that much edge with
        // `side`. It is still a neighbor.
        let [side, top, rest @ ..] = ids::<9>();
        let mut l = Layout::new(side);
        l.split(side, Direction::Right, top).unwrap();
        for &b in &rest[..7] {
            l.split(top, Direction::Down, b).unwrap();
            l.set_divider(top, Direction::Down, 0.0).unwrap();
        }
        let height = l.rects()[1].1.height;
        assert!(height < 1e-9, "{height}");
        assert_eq!(l.neighbor(top, Direction::Left), Ok(Some(side)));
        assert_eq!(l.neighbor(top, Direction::Right), Ok(None));
        assert_eq!(l.neighbor(top, Direction::Up), Ok(None));
        assert_eq!(l.neighbor(top, Direction::Down), Ok(Some(rest[6])));
        // The longest shared edge from `side` is the first, 0.95-high split.
        assert_eq!(l.neighbor(side, Direction::Right), Ok(Some(rest[0])));

        // From the review: thirteen splits below y = 0.5 leave `tiny` so
        // short that its two ends round to the same number.
        let [side, top, tiny, rest @ ..] = ids::<16>();
        let mut l = Layout::new(side);
        l.split(side, Direction::Right, top).unwrap();
        l.split(top, Direction::Down, tiny).unwrap();
        for &b in &rest {
            l.split(tiny, Direction::Down, b).unwrap();
            l.set_divider(tiny, Direction::Down, 0.0).unwrap();
        }
        let r = l.rects()[2].1;
        assert!(r.height > 0.0 && r.y + r.height == r.y, "{r:?}");
        assert_eq!(l.neighbor(tiny, Direction::Left), Ok(Some(side)));
        assert_eq!(l.neighbor(tiny, Direction::Up), Ok(Some(top)));
        assert_eq!(l.neighbor(tiny, Direction::Down), Ok(Some(rest[12])));
        assert_eq!(l.neighbor(side, Direction::Right), Ok(Some(top)));
    }

    #[test]
    fn serde_round_trip_and_validation() {
        let (l, [a, ..]) = three();
        let json = serde_json::to_value(&l).unwrap();
        assert_eq!(json["split"]["orientation"], "horizontal");
        assert_eq!(json["split"]["first"]["block"], a.to_string());
        let back: Layout = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, l);

        let mut bad = json.clone();
        bad["split"]["ratio"] = 1.0.into();
        assert!(serde_json::from_value::<Layout>(bad).is_err());
        let mut dup = json;
        dup["split"]["first"]["block"] = dup["split"]["second"]["split"]["first"]["block"].clone();
        assert!(serde_json::from_value::<Layout>(dup).is_err());
    }
}
