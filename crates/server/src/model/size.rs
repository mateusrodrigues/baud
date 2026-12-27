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

    /// This size held to the largest pane a client takes
    /// ([`CellSize::capped`]): a viewport can say 65,535 by 65,535, and
    /// terminals that size would take all the memory there is.
    ///
    /// [`CellSize::capped`]: baud_proto::methods::session::CellSize::capped
    pub fn capped(self) -> Size {
        let c = baud_proto::methods::session::CellSize {
            cols: self.cols,
            rows: self.rows,
        }
        .capped();
        Size::new(c.cols, c.rows)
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
///
/// The server has a default ([`Model::set_default_size_policy`]) and each
/// session may override it ([`Model::set_session_size_policy`]).
///
/// [`Model::set_default_size_policy`]: super::Model::set_default_size_policy
/// [`Model::set_session_size_policy`]: super::Model::set_session_size_policy
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SizePolicy {
    /// The client that acted most recently (attached, sent input, or was
    /// resized by its user) sets the size; the others letterbox. The default.
    #[default]
    LatestActive,
    /// The smallest viewport in each dimension across attached clients, so
    /// every client shows the whole window. A small client shrinks it for
    /// everyone.
    Smallest,
    /// Always this size, whoever is attached: stable for scripts, CI and
    /// recordings. Every client letterboxes or scales.
    Fixed(Size),
}

/// Why a client's viewport changed, which decides whether the report counts
/// as activity under [`SizePolicy::LatestActive`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeCause {
    /// The user resized the client, as by dragging a desktop window. Counts
    /// as activity, so this client takes over the size.
    User,
    /// Anything else: rotation, an on-screen keyboard, a window getting focus
    /// or layout changes in the client. Recorded, but not activity, so it
    /// doesn't take the size from the client being typed on.
    Automatic,
}
