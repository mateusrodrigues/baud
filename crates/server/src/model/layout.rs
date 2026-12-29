//! Window layouts as split trees.
//!
//! A layout is a binary tree. Leaves are blocks; inner nodes are splits that
//! divide their area in two along one axis. Because a split always has
//! exactly two children there are no empty or single-child splits by
//! construction, and closing a block hands its whole area to its sibling.
//!
//! Each split stores one ratio, the share of its area given to the first
//! child (left or top). Ratios stay within [`MIN_RATIO`, `1 - MIN_RATIO`].
//!
//! Given the window's size in cells, [`Layout::cells`] turns the ratios into
//! whole cells. Operations that take that size keep every block at least
//! [`MIN_BLOCK`]: splits fail when a half would be smaller, and dividers stop
//! before any block in the subtrees they move gets smaller. Ratios are never
//! rewritten when the window shrinks; the cell projection absorbs it instead,
//! so the proportions come back when the window grows again.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::id::BlockId;
use super::size::{DIVIDER_CELLS, MIN_BLOCK, Size};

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
pub(crate) enum Side {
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

    /// The fewest cells along `axis` this subtree needs so that every block
    /// in it gets at least [`MIN_BLOCK`].
    fn min_extent(&self, axis: Orientation) -> u32 {
        match self {
            Self::Block(_) => MIN_BLOCK.along(axis).into(),
            Self::Split(s) if s.orientation == axis => {
                s.first.min_extent(axis) + u32::from(DIVIDER_CELLS) + s.second.min_extent(axis)
            }
            Self::Split(s) => s.first.min_extent(axis).max(s.second.min_extent(axis)),
        }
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

/// A block's area in whole cells, with the origin at the window's top left.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CellRect {
    pub col: u16,
    pub row: u16,
    pub cols: u16,
    pub rows: u16,
}

impl CellRect {
    fn extent(self, orientation: Orientation) -> u16 {
        Size::new(self.cols, self.rows).along(orientation)
    }

    /// Divides this area for `split`: the first child gets the ratio's share
    /// of the cells left after the divider, rounded, then moved as little as
    /// needed for both subtrees to get their minimum.
    fn divide(self, split: &Split) -> (CellRect, CellRect) {
        let o = split.orientation;
        let avail = u32::from(self.extent(o).saturating_sub(DIVIDER_CELLS));
        let lo = split.first.min_extent(o);
        let hi = avail.saturating_sub(split.second.min_extent(o));
        let wanted = (f64::from(avail) * split.ratio).round() as u32;
        // `max` last: if the area is too small for both (only when called
        // below the layout's minimum), the first child keeps its minimum.
        let first = wanted.min(hi).max(lo).min(avail) as u16;
        let second = (avail as u16) - first;
        let skip = first + DIVIDER_CELLS;
        match o {
            Orientation::Horizontal => (
                CellRect {
                    cols: first,
                    ..self
                },
                CellRect {
                    col: self.col + skip,
                    cols: second,
                    ..self
                },
            ),
            Orientation::Vertical => (
                CellRect {
                    rows: first,
                    ..self
                },
                CellRect {
                    row: self.row + skip,
                    rows: second,
                    ..self
                },
            ),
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
    /// Splitting `block` along `orientation` would leave a block smaller than
    /// [`MIN_BLOCK`]: it has `have` cells that way and needs `need`.
    NoSpace {
        block: BlockId,
        orientation: Orientation,
        have: u16,
        need: u16,
    },
    /// The layout would need `need` cells along `orientation` to give every
    /// block [`MIN_BLOCK`], more than any window has (`u16::MAX`).
    TooLarge { orientation: Orientation, need: u32 },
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
            Self::NoSpace {
                block,
                orientation,
                have,
                need,
            } => {
                let unit = match orientation {
                    Orientation::Horizontal => "column",
                    Orientation::Vertical => "row",
                };
                let plural = if *have == 1 { "" } else { "s" };
                write!(
                    f,
                    "no space to split {block}: it has {have} {unit}{plural} \
                     and needs at least {need}"
                )
            }
            Self::TooLarge { orientation, need } => {
                let unit = match orientation {
                    Orientation::Horizontal => "columns",
                    Orientation::Vertical => "rows",
                };
                write!(
                    f,
                    "the layout needs {need} {unit}, more than a window can have ({})",
                    u16::MAX
                )
            }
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
    ///
    /// With the window's `size` in cells, fails with
    /// [`LayoutError::NoSpace`] if either half would be smaller than
    /// [`MIN_BLOCK`]. Without it, only ratios are checked.
    pub fn split(
        &mut self,
        target: BlockId,
        direction: Direction,
        new: BlockId,
        size: Option<Size>,
    ) -> Result<(), LayoutError> {
        if self.contains(new) {
            return Err(LayoutError::Duplicate(new));
        }
        let path = self.check_split(target, direction, size)?;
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
        // Only a split without a window size can get here with a layout too
        // big for any window; undo it.
        if let Err(e) = self.check_fits() {
            *self.root.at_mut(&path) = Node::Block(target);
            return Err(e);
        }
        Ok(())
    }

    /// Fails if even the largest window can't give every block
    /// [`MIN_BLOCK`].
    fn check_fits(&self) -> Result<(), LayoutError> {
        for orientation in [Orientation::Horizontal, Orientation::Vertical] {
            let need = self.root.min_extent(orientation);
            if need > u32::from(u16::MAX) {
                return Err(LayoutError::TooLarge { orientation, need });
            }
        }
        Ok(())
    }

    /// Checks that `target` can be split towards `direction` in a window of
    /// `size`, returning the path to it.
    pub(crate) fn check_split(
        &self,
        target: BlockId,
        direction: Direction,
        size: Option<Size>,
    ) -> Result<Vec<Side>, LayoutError> {
        let path = self
            .root
            .path_to(target)
            .ok_or(LayoutError::NotFound(target))?;
        if let Some(size) = size {
            let orientation = direction.orientation();
            let have = self.cell_path(&path, size)[path.len()].extent(orientation);
            let need = 2 * MIN_BLOCK.along(orientation) + DIVIDER_CELLS;
            if have < need {
                return Err(LayoutError::NoSpace {
                    block: target,
                    orientation,
                    have,
                    need,
                });
            }
        }
        Ok(path)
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
    /// clamped as [`set_divider`](Self::set_divider) clamps it.
    pub fn resize(
        &mut self,
        block: BlockId,
        direction: Direction,
        delta: f64,
        size: Option<Size>,
    ) -> Result<f64, LayoutError> {
        if !delta.is_finite() {
            return Err(LayoutError::BadRatio(delta));
        }
        let delta = if direction.is_forward() {
            delta
        } else {
            -delta
        };
        self.move_divider(block, direction, size, |ratio| ratio + delta)
    }

    /// Moves the divider on `block`'s `direction` side so that what is past
    /// it (on its right, or below) starts at column or row `to` of a window
    /// of `size`, as near as [`set_divider`](Self::set_divider) allows.
    pub fn place_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        to: u16,
        size: Size,
    ) -> Result<f64, LayoutError> {
        let (path, depth) = self.divider_path(block, direction)?;
        let depth = depth.ok_or(LayoutError::NoDivider(block, direction))?;
        let o = direction.orientation();
        let split = self.cell_path(&path[..depth], size)[depth];
        let start = match o {
            Orientation::Horizontal => split.col,
            Orientation::Vertical => split.row,
        };
        let first = to.saturating_sub(start).saturating_sub(DIVIDER_CELLS);
        let avail = split.extent(o).saturating_sub(DIVIDER_CELLS).max(1);
        self.set_divider(
            block,
            direction,
            f64::from(first) / f64::from(avail),
            Some(size),
        )
    }

    /// Sets the ratio of the split whose divider is on `block`'s `direction`
    /// side, as a client does when the user drags that divider. The ratio is
    /// the first child's share and is clamped to the allowed range.
    ///
    /// With the window's `size` in cells, the ratio is also clamped so that
    /// each side of the split keeps enough cells for every block in it to get
    /// [`MIN_BLOCK`], however deeply that side is split.
    pub fn set_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        ratio: f64,
        size: Option<Size>,
    ) -> Result<f64, LayoutError> {
        if !ratio.is_finite() {
            return Err(LayoutError::BadRatio(ratio));
        }
        self.move_divider(block, direction, size, |_| ratio)
    }

    /// Sets the ratio of the split whose divider is on `block`'s `direction`
    /// side to `new(old ratio)`, clamped.
    fn move_divider(
        &mut self,
        block: BlockId,
        direction: Direction,
        size: Option<Size>,
        new: impl FnOnce(f64) -> f64,
    ) -> Result<f64, LayoutError> {
        let (path, depth) = self.divider_path(block, direction)?;
        let depth = depth.ok_or(LayoutError::NoDivider(block, direction))?;
        let path = &path[..depth];
        let (mut lo, mut hi) = (MIN_RATIO, 1.0 - MIN_RATIO);
        if let Some(size) = size {
            let area = self.cell_path(path, size)[depth];
            let Node::Split(s) = self.root.at(path) else {
                unreachable!("found a split at this depth");
            };
            let avail = f64::from(area.extent(s.orientation).saturating_sub(DIVIDER_CELLS));
            let o = s.orientation;
            let cell_lo = f64::from(s.first.min_extent(o)) / avail;
            let cell_hi = 1.0 - f64::from(s.second.min_extent(o)) / avail;
            // Disjoint only if a side needs more than 95% of the split; then
            // the ratio stays in range and the cell projection makes room.
            if cell_lo.max(lo) <= cell_hi.min(hi) {
                (lo, hi) = (cell_lo.max(lo), cell_hi.min(hi));
            }
        }
        let Node::Split(split) = self.root.at_mut(path) else {
            unreachable!("found a split at this depth");
        };
        split.ratio = new(split.ratio).clamp(lo, hi);
        Ok(split.ratio)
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

    /// The smallest window, in cells, in which every block gets at least
    /// [`MIN_BLOCK`]. Always representable: layouts that would need more than
    /// `u16::MAX` cells either way are rejected.
    pub fn min_size(&self) -> Size {
        let extent =
            |o| u16::try_from(self.root.min_extent(o)).expect("validated layouts fit in a window");
        Size::new(
            extent(Orientation::Horizontal),
            extent(Orientation::Vertical),
        )
    }

    /// The size the layout is laid out at in a window of `size`: `size`
    /// grown to [`min_size`](Self::min_size) where it falls short. Blocks are
    /// never made smaller than [`MIN_BLOCK`]; a client whose viewport is
    /// smaller than this letterboxes (crops or scales) like any client that
    /// is smaller than the window.
    pub fn effective_size(&self, size: Size) -> Size {
        size.max(self.min_size())
    }

    /// Every block with its area in cells, in reading order, laid out at
    /// [`effective_size(size)`](Self::effective_size).
    pub fn cells(&self, size: Size) -> Vec<(BlockId, CellRect)> {
        fn walk(node: &Node, rect: CellRect, out: &mut Vec<(BlockId, CellRect)>) {
            match node {
                Node::Block(id) => out.push((*id, rect)),
                Node::Split(s) => {
                    let (a, b) = rect.divide(s);
                    walk(&s.first, a, out);
                    walk(&s.second, b, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, self.window_cells(size), &mut out);
        out
    }

    fn window_cells(&self, size: Size) -> CellRect {
        let size = self.effective_size(size);
        CellRect {
            col: 0,
            row: 0,
            cols: size.cols,
            rows: size.rows,
        }
    }

    /// The cell area of each node along `path`, root first.
    fn cell_path(&self, path: &[Side], size: Size) -> Vec<CellRect> {
        let mut rect = self.window_cells(size);
        let mut out = vec![rect];
        for (i, &side) in path.iter().enumerate() {
            let Node::Split(s) = self.root.at(&path[..i]) else {
                unreachable!("path runs past a leaf");
            };
            let (a, b) = rect.divide(s);
            rect = if side == Side::First { a } else { b };
            out.push(rect);
        }
        out
    }

    /// The block across `block`'s edge on the `direction` side, as laid out
    /// in cells in a window of `size` (see [`cells`](Self::cells)), if any.
    ///
    /// This is what a user sees, so focus moves use it. Rounding and the
    /// minimum block size can make cell adjacency differ from the ratios'
    /// ([`neighbor`](Self::neighbor)): a block that shares a long stretch of
    /// edge in ratios may only touch a corner in cells. Of the blocks across
    /// the edge, picks the one sharing the most cells of it, then the first
    /// in reading order. Cells are whole numbers, so there is no rounding.
    pub fn cell_neighbor(
        &self,
        block: BlockId,
        direction: Direction,
        size: Size,
    ) -> Result<Option<BlockId>, LayoutError> {
        let cells = self.cells(size);
        let &(_, r) = cells
            .iter()
            .find(|(id, _)| *id == block)
            .ok_or(LayoutError::NotFound(block))?;
        // (position of the edge, start and end of its span) of a rect's side,
        // in i32 so the far side of a divider is a plain addition.
        let side = |r: &CellRect, d: Direction| -> (i32, i32, i32) {
            let (c, w) = (i32::from(r.col), i32::from(r.cols));
            let (y, h) = (i32::from(r.row), i32::from(r.rows));
            match d {
                Direction::Left => (c, y, y + h),
                Direction::Right => (c + w, y, y + h),
                Direction::Up => (y, c, c + w),
                Direction::Down => (y + h, c, c + w),
            }
        };
        let (opposite, gap) = match direction {
            Direction::Left => (Direction::Right, -i32::from(DIVIDER_CELLS)),
            Direction::Right => (Direction::Left, i32::from(DIVIDER_CELLS)),
            Direction::Up => (Direction::Down, -i32::from(DIVIDER_CELLS)),
            Direction::Down => (Direction::Up, i32::from(DIVIDER_CELLS)),
        };
        let (edge, start, end) = side(&r, direction);
        let mut best: Option<(BlockId, i32)> = None;
        for (id, other) in &cells {
            let (e, s, t) = side(other, opposite);
            let shared = end.min(t) - start.max(s);
            if *id != block && e == edge + gap && shared > 0 && best.is_none_or(|(_, n)| shared > n)
            {
                best = Some((*id, shared));
            }
        }
        Ok(best.map(|(id, _)| id))
    }

    /// The block across `block`'s edge on the `direction` side, if any, by
    /// the layout's ratios, independent of any window size.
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

    /// Checks the invariants: ratios in range, no block twice, and a minimum
    /// size that a window can have.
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
        self.check_fits()?;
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
        l.split(a, Direction::Right, b, None).unwrap();
        l.split(b, Direction::Down, c, None).unwrap();
        (l, [a, b, c])
    }

    #[test]
    fn split_places_new_block_on_the_given_side() {
        let [a, b, c] = ids();
        let mut l = Layout::new(a);
        l.split(a, Direction::Left, b, None).unwrap();
        assert_eq!(l.blocks(), vec![b, a]);
        l.split(a, Direction::Up, c, None).unwrap();
        assert_eq!(l.blocks(), vec![b, c, a]);
        let ra = rect_of(&l, a);
        assert_eq!((ra.x, ra.y, ra.width, ra.height), (0.5, 0.5, 0.5, 0.5));
    }

    #[test]
    fn split_rejects_unknown_target_and_duplicates() {
        let (mut l, [a, b, _]) = three();
        let x = BlockId::new();
        assert_eq!(
            l.split(x, Direction::Right, BlockId::new(), None),
            Err(LayoutError::NotFound(x))
        );
        assert_eq!(
            l.split(a, Direction::Right, b, None),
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
        assert_eq!(l.resize(a, Direction::Right, 0.1, None), Ok(0.6));
        assert_eq!(rect_of(&l, a).width, 0.6);
        // c grows left by moving the same divider.
        let r = l.resize(c, Direction::Left, 0.2, None).unwrap();
        assert!((r - 0.4).abs() < 1e-12);
        // b grows down via the inner split.
        assert_eq!(l.resize(b, Direction::Down, 0.25, None), Ok(0.75));
        // a has no divider on its left, c none below.
        assert_eq!(
            l.resize(a, Direction::Left, 0.1, None),
            Err(LayoutError::NoDivider(a, Direction::Left))
        );
        assert_eq!(
            l.resize(c, Direction::Down, 0.1, None),
            Err(LayoutError::NoDivider(c, Direction::Down))
        );
        // Clamped.
        assert_eq!(
            l.resize(a, Direction::Right, 5.0, None),
            Ok(1.0 - MIN_RATIO)
        );
        assert_eq!(
            l.set_divider(a, Direction::Right, -1.0, None),
            Ok(MIN_RATIO)
        );
        assert!(matches!(
            l.resize(a, Direction::Right, f64::NAN, None),
            Err(LayoutError::BadRatio(_))
        ));
        l.validate().unwrap();
    }

    #[test]
    fn a_divider_goes_to_a_column_or_row() {
        let (mut l, [a, b, c]) = three();
        let size = Size::new(83, 25);
        let start = |l: &Layout, block| {
            let cells = l.cells(size);
            let (_, r) = cells.iter().find(|(id, _)| *id == block).unwrap();
            (r.col, r.row)
        };
        // Exactly there, whichever side it is moved from.
        for col in 5..79 {
            l.place_divider(a, Direction::Right, col, size).unwrap();
            assert_eq!(start(&l, b), (col, 0));
            l.place_divider(c, Direction::Left, col - 1, size).unwrap();
            assert_eq!(start(&l, c).0, col - 1);
        }
        for row in 2..24 {
            l.place_divider(b, Direction::Down, row, size).unwrap();
            assert_eq!(start(&l, c).1, row);
        }
        // Not past where every block has room.
        l.place_divider(b, Direction::Down, 900, size).unwrap();
        assert_eq!(start(&l, c).1, 24);
        l.place_divider(b, Direction::Down, 0, size).unwrap();
        assert_eq!(start(&l, c).1, 1);
        assert_eq!(
            l.place_divider(a, Direction::Left, 3, size),
            Err(LayoutError::NoDivider(a, Direction::Left))
        );
        // A split inside another counts from its own start.
        l.place_divider(a, Direction::Right, 40, size).unwrap();
        let d = BlockId::new();
        l.split(b, Direction::Right, d, Some(size)).unwrap();
        l.place_divider(d, Direction::Left, 70, size).unwrap();
        assert_eq!(start(&l, d).0, 70);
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
        l.set_divider(b, Direction::Down, 0.3, None).unwrap();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(c)));
        // Equal overlap picks the top one.
        l.set_divider(b, Direction::Down, 0.5, None).unwrap();
        assert_eq!(l.neighbor(a, Direction::Right), Ok(Some(b)));
    }

    #[test]
    fn neighbor_ties_survive_rounding() {
        // From the review: the two right-hand blocks are both 0.35 high, but
        // their overlaps with `a` round differently.
        let [top, a, b, c] = ids();
        let mut l = Layout::new(top);
        l.split(top, Direction::Down, a, None).unwrap();
        l.set_divider(top, Direction::Down, 0.3, None).unwrap();
        l.split(a, Direction::Right, b, None).unwrap();
        l.split(b, Direction::Down, c, None).unwrap();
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
            l.split(first, Direction::Right, b, None).unwrap();
            l.set_divider(first, Direction::Right, 0.0, None).unwrap();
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
        l.split(side, Direction::Right, top, None).unwrap();
        for &b in &rest[..7] {
            l.split(top, Direction::Down, b, None).unwrap();
            l.set_divider(top, Direction::Down, 0.0, None).unwrap();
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
        l.split(side, Direction::Right, top, None).unwrap();
        l.split(top, Direction::Down, tiny, None).unwrap();
        for &b in &rest {
            l.split(tiny, Direction::Down, b, None).unwrap();
            l.set_divider(tiny, Direction::Down, 0.0, None).unwrap();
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

    fn cell_of(layout: &Layout, size: Size, b: BlockId) -> CellRect {
        layout
            .cells(size)
            .into_iter()
            .find(|(id, _)| *id == b)
            .unwrap()
            .1
    }

    const SIZE: Size = Size::new(80, 24);

    #[test]
    fn cells_round_ratios_and_tile_the_window() {
        let (mut l, [a, b, c]) = three();
        let cell = |l: &Layout, b| {
            let r = cell_of(l, SIZE, b);
            (r.col, r.row, r.cols, r.rows)
        };
        assert_eq!(cell(&l, a), (0, 0, 40, 24));
        assert_eq!(cell(&l, b), (40, 0, 40, 12));
        assert_eq!(cell(&l, c), (40, 12, 40, 12));
        l.set_divider(a, Direction::Right, 0.33, Some(SIZE))
            .unwrap();
        // 80 * 0.33 = 26.4 rounds to 26.
        assert_eq!(cell(&l, a), (0, 0, 26, 24));
        assert_eq!(cell(&l, b), (26, 0, 54, 12));
        assert_eq!(l.min_size(), Size::new(4, 2));
    }

    #[test]
    fn split_needs_room_for_two_minimum_blocks() {
        let [a, b, c, d] = ids();
        let mut l = Layout::new(a);
        let tiny = Size::new(5, 1);
        l.split(a, Direction::Right, b, Some(tiny)).unwrap();
        // a has 2 or 3 columns; neither fits two blocks of two.
        let have = cell_of(&l, tiny, a).cols;
        assert_eq!(
            l.split(a, Direction::Right, c, Some(tiny)),
            Err(LayoutError::NoSpace {
                block: a,
                orientation: Orientation::Horizontal,
                have,
                need: 2 * MIN_BLOCK.cols + DIVIDER_CELLS,
            })
        );
        // One row can't be stacked.
        let e = l.split(a, Direction::Down, d, Some(tiny)).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!("no space to split {a}: it has 1 row and needs at least 2")
        );
        // A failed split changes nothing.
        assert_eq!(l.blocks(), vec![a, b]);
    }

    #[test]
    fn dividers_keep_the_whole_far_subtree_at_its_minimum() {
        // a | (b | (c | d)): the right side needs 3 * 2 = 6 of 80 columns.
        let [a, b, c, d] = ids();
        let mut l = Layout::new(a);
        l.split(a, Direction::Right, b, Some(SIZE)).unwrap();
        l.split(b, Direction::Right, c, Some(SIZE)).unwrap();
        l.split(c, Direction::Right, d, Some(SIZE)).unwrap();
        let r = l
            .set_divider(a, Direction::Right, 0.95, Some(SIZE))
            .unwrap();
        assert!((r - 74.0 / 80.0).abs() < 1e-12, "{r}");
        for (_, r) in l.cells(SIZE) {
            assert!(r.cols >= MIN_BLOCK.cols, "{r:?}");
        }
        assert_eq!(cell_of(&l, SIZE, d).cols, 2);
        // Without a size only the ratio range applies.
        assert_eq!(l.set_divider(a, Direction::Right, 0.95, None), Ok(0.95));
        // Moving the left edge of the deepest pair clamps against b's side.
        assert_eq!(
            l.resize(c, Direction::Left, 1.0, Some(SIZE)),
            l.set_divider(b, Direction::Right, 0.0, Some(SIZE))
        );
    }

    #[test]
    fn shrinking_keeps_ratios_and_lays_out_at_the_minimum() {
        let (mut l, [a, ..]) = three();
        l.set_divider(a, Direction::Right, 0.25, Some(SIZE))
            .unwrap();
        let before = l.clone();
        // Smaller than the layout's minimum of 4x2.
        let small = Size::new(3, 1);
        assert_eq!(l.effective_size(small), Size::new(4, 2));
        let cells = l.cells(small);
        assert_eq!(
            cells
                .iter()
                .map(|(_, r)| (r.cols, r.rows))
                .collect::<Vec<_>>(),
            vec![(2, 2), (2, 1), (2, 1)]
        );
        // Just above it, rounding gives a 1 column; the clamp gives it 2.
        let r = cell_of(&l, Size::new(5, 2), a);
        assert_eq!(r.cols, 2);
        // Nothing was rewritten, so the proportions return at full size.
        assert_eq!(l, before);
        assert_eq!(cell_of(&l, SIZE, a).cols, 20);
    }

    /// `n` blocks side by side (or stacked), split as evenly as possible.
    fn row(blocks: &[BlockId], orientation: Orientation) -> Node {
        match blocks {
            [b] => Node::Block(*b),
            _ => {
                let (first, second) = blocks.split_at(blocks.len() / 2);
                Node::Split(Split {
                    orientation,
                    ratio: 0.5,
                    first: Box::new(row(first, orientation)),
                    second: Box::new(row(second, orientation)),
                })
            }
        }
    }

    #[test]
    fn layouts_too_large_for_any_window_are_rejected() {
        // From review: 32,768 blocks side by side need 65,536 columns.
        let blocks: Vec<BlockId> = (0..32_768).map(|_| BlockId::new()).collect();
        assert_eq!(
            Layout::try_from(row(&blocks, Orientation::Horizontal)),
            Err(LayoutError::TooLarge {
                orientation: Orientation::Horizontal,
                need: 65_536,
            })
        );
        // Stacked, they need only 32,768 rows.
        let stacked = Layout::try_from(row(&blocks, Orientation::Vertical)).unwrap();
        assert_eq!(stacked.min_size(), Size::new(2, 32_768));

        // One fewer fits, exactly at 65,534 columns, and every block gets its
        // minimum at the largest window.
        let mut l = Layout::try_from(row(&blocks[1..], Orientation::Horizontal)).unwrap();
        assert_eq!(l.min_size(), Size::new(65_534, 1));
        let max = Size::new(u16::MAX, u16::MAX);
        assert!(l.cells(max).iter().all(|(_, r)| r.cols >= MIN_BLOCK.cols));
        // A ratio-only split that would cross the limit fails and changes
        // nothing; across it is fine.
        let before = l.clone();
        let e = l
            .split(blocks[1], Direction::Right, blocks[0], None)
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "the layout needs 65536 columns, more than a window can have (65535)"
        );
        assert_eq!(l, before);
        l.split(blocks[1], Direction::Down, blocks[0], None)
            .unwrap();
    }
}
