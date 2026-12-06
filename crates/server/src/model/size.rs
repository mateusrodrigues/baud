//! Sizes in terminal cells, and the policy that picks a window's size when
//! several clients of different sizes view it.
//!
//! A pane has one size, so a window has one size in cells, shared by every
//! client that shows it. The [`SizePolicy`] decides which client's viewport
//! that is; clients of another size letterbox (or scale) the window. See
//! `docs/proposals/pane-size-policy.md` for the parts still open.

use serde::{Deserialize, Serialize};

use super::layout::Orientation;

/// A size in terminal cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }

    /// The larger of each dimension.
    pub fn max(self, other: Size) -> Size {
        Size::new(self.cols.max(other.cols), self.rows.max(other.rows))
    }

    /// The extent a split with this orientation divides: columns for side by
    /// side, rows for stacked.
    pub fn along(self, orientation: Orientation) -> u16 {
        match orientation {
            Orientation::Horizontal => self.cols,
            Orientation::Vertical => self.rows,
        }
    }
}

/// The smallest block a layout may hold. Splits that would make a block
/// smaller fail, and dividers stop before any block gets smaller.
///
/// Not configurable yet (see the proposal); a constant keeps that choice easy
/// to change.
pub const MIN_BLOCK: Size = Size::new(2, 1);

/// Cells a divider between two blocks takes along the split's axis. Zero:
/// graphical clients draw dividers between cells. A text client that needs a
/// cell for each border would need this to be 1 (see the proposal).
pub const DIVIDER_CELLS: u16 = 0;

/// A new window's size until a client attached to its session reports one.
pub const DEFAULT_WINDOW_SIZE: Size = Size::new(80, 24);

/// Which attached client's viewport sets the size of a session's windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SizePolicy {
    /// The client that attached, typed or otherwise acted most recently sets
    /// the size; the others letterbox. The plan's default.
    #[default]
    LatestActive,
}
