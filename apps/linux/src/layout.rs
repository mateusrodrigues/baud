//! Where panes and the dividers between them go, in pixels.
//!
//! The server lays a window's blocks out in whole cells, edge to edge: a
//! divider takes no cells. On screen each pane has padding around its text
//! and a line between it and the next, so the window gives up that room:
//! every column a divider is at moves what is right of it along by the same
//! gap, whichever rows the divider spans. Text then lines up across panes
//! stacked over each other, as it does in the server's grid.

use baud_client_core::session::{Block, Session, Window};
use baud_client_core::{BlockId, WindowId};
use baud_proto::methods::session::{CellArea, Direction};

/// Space between a pane's edge and its text, in logical pixels.
pub const PADDING: i32 = 4;

/// How thick the line between two panes is, in logical pixels.
pub const LINE: i32 = 1;

/// What a divider adds between the text on its two sides.
const GAP: i32 = 2 * PADDING + LINE;

/// One direction of a window's layout.
#[derive(Clone, Debug, PartialEq)]
pub struct Axis {
    /// Where its dividers are, in cells, in order.
    cuts: Vec<u16>,
    cells: u16,
    /// A cell's side in logical pixels: fractional on a scaled screen.
    cell: f64,
    /// The logical pixels there are.
    extent: i32,
}

impl Axis {
    /// The columns, then the rows, of a window of `size` cells with these
    /// blocks, in `room` pixels.
    pub fn both(
        blocks: &[Block],
        (cols, rows): (u16, u16),
        cell: (f64, f64),
        room: (i32, i32),
    ) -> (Self, Self) {
        let (across, down) = cuts(blocks);
        let axis = |cuts, cells, cell, extent| Self {
            cuts,
            cells,
            cell,
            extent,
        };
        (
            axis(across, cols, cell.0, room.0),
            axis(down, rows, cell.1, room.1),
        )
    }

    /// The pixel a pane whose first cell is `at` starts at.
    fn start(&self, at: u16) -> i32 {
        let gaps = self.cuts.iter().filter(|&&c| c <= at).count() as i32;
        (f64::from(at) * self.cell).ceil() as i32 + gaps * GAP
    }

    /// Where a pane of `len` cells from `at` starts, and how long it is.
    /// The last one has the room that isn't a whole cell too.
    pub fn span(&self, at: u16, len: u16) -> (i32, i32) {
        let start = self.start(at);
        let end = at.saturating_add(len);
        let end = if self.cuts.contains(&end) {
            self.start(end) - LINE
        } else {
            // Past the room if the window is larger than this one shows.
            (self.start(end) + 2 * PADDING).max(self.extent)
        };
        (start, (end - start).max(1))
    }

    /// The cell a divider at `from` goes to when it is dragged `by` pixels.
    pub fn dragged(&self, from: u16, by: f64) -> u16 {
        let to = f64::from(from) + (by / self.cell).round();
        to.clamp(0.0, f64::from(self.cells)) as u16
    }
}

/// The columns and the rows that dividers are at.
fn cuts(blocks: &[Block]) -> (Vec<u16>, Vec<u16>) {
    let cuts = |of: fn(&CellArea) -> u16| {
        let mut all: Vec<u16> = blocks.iter().map(|b| of(&b.area)).collect();
        all.retain(|&c| c > 0);
        all.sort_unstable();
        all.dedup();
        all
    };
    (cuts(|a| a.col), cuts(|a| a.row))
}

/// The cells a session's windows have room for in `room` logical pixels.
/// They all have one size, so the window with the most dividers decides:
/// going from tab to tab then resizes nothing.
pub fn viewport(session: Option<&Session>, cell: (f64, f64), room: (i32, i32)) -> (u16, u16) {
    let most = session
        .into_iter()
        .flat_map(|s| &s.windows)
        .map(|w| {
            let (across, down) = cuts(&w.blocks);
            (across.len(), down.len())
        })
        .fold((0, 0), |a, b| (a.0.max(b.0), a.1.max(b.1)));
    let fit = |room: i32, cell: f64, cuts: usize| {
        let text = room - 2 * PADDING - cuts as i32 * GAP;
        (f64::from(text) / cell).floor().max(1.0) as u16
    };
    (fit(room.0, cell.0, most.0), fit(room.1, cell.1, most.1))
}

/// A stretch of a divider: the one on `side` of `block`, as long as the
/// block's side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divider {
    pub block: BlockId,
    /// [`Direction::Right`] or [`Direction::Down`].
    pub side: Direction,
    /// The column or row past it.
    pub at: u16,
    /// The block's first row or column, and how many it has.
    pub along: (u16, u16),
}

/// The dividers of a window of `size` cells.
pub fn dividers(blocks: &[Block], (cols, rows): (u16, u16)) -> Vec<Divider> {
    let mut out = Vec::new();
    for Block { id, area: a, .. } in blocks {
        let mut side = |side, at, end, along| {
            if at < end {
                out.push(Divider {
                    block: id.clone(),
                    side,
                    at,
                    along,
                });
            }
        };
        side(Direction::Right, a.col + a.cols, cols, (a.row, a.rows));
        side(Direction::Down, a.row + a.rows, rows, (a.col, a.cols));
    }
    out
}

/// The divider that resizing a block towards `towards` moves, and which way:
/// the one on that side or, at the window's edge, the one on the other side.
pub fn divider_to_move(
    blocks: &[Block],
    block: &BlockId,
    towards: Direction,
) -> Option<(Direction, u16, i32)> {
    let a = blocks.iter().find(|b| &b.id == block)?.area;
    let (first, last, near, far, step) = match towards {
        Direction::Left => (a.col, a.col + a.cols, Direction::Left, Direction::Right, -1),
        Direction::Right => (a.col, a.col + a.cols, Direction::Left, Direction::Right, 1),
        Direction::Up => (a.row, a.row + a.rows, Direction::Up, Direction::Down, -1),
        Direction::Down => (a.row, a.row + a.rows, Direction::Up, Direction::Down, 1),
    };
    let (across, down) = cuts(blocks);
    let cuts = match towards {
        Direction::Left | Direction::Right => across,
        Direction::Up | Direction::Down => down,
    };
    if cuts.contains(&last) {
        Some((far, last, step))
    } else {
        (first > 0).then_some((near, first, step))
    }
}

/// The block next to `block` on one side: the one that shares the most of
/// that side.
pub fn neighbor<'a>(
    blocks: &'a [Block],
    block: &BlockId,
    towards: Direction,
) -> Option<&'a BlockId> {
    let a = blocks.iter().find(|b| &b.id == block)?.area;
    let shared = |a: (u16, u16), b: (u16, u16)| {
        let end = (a.0 + a.1).min(b.0 + b.1);
        end.saturating_sub(a.0.max(b.0))
    };
    let mut best: Option<(u16, &BlockId)> = None;
    for Block { id, area: b, .. } in blocks {
        let (touches, share) = match towards {
            Direction::Left => (b.col + b.cols == a.col, true),
            Direction::Right => (a.col + a.cols == b.col, true),
            Direction::Up => (b.row + b.rows == a.row, false),
            Direction::Down => (a.row + a.rows == b.row, false),
        };
        let share = if share {
            shared((a.row, a.rows), (b.row, b.rows))
        } else {
            shared((a.col, a.cols), (b.col, b.cols))
        };
        if touches && share > 0 && best.is_none_or(|(most, _)| share > most) {
            best = Some((share, id));
        }
    }
    best.map(|(_, id)| id)
}

/// The window `by` tabs along from `from`, around the ends.
pub fn window_along(session: &Session, from: &WindowId, by: isize) -> Option<WindowId> {
    let at = session.windows.iter().position(|w| &w.id == from)?;
    let to = (at as isize + by).rem_euclid(session.windows.len() as isize);
    Some(session.windows[to as usize].id.clone())
}

/// Puts the session's windows in this order.
pub fn arrange(session: &mut Session, order: &[WindowId]) {
    let at = |w: &Window| order.iter().position(|id| id == &w.id);
    session.windows.sort_by_key(|w| at(w).unwrap_or(usize::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_proto::methods::session::CellSize;

    const SIZE: (u16, u16) = (80, 24);

    fn block(id: &str, col: u16, row: u16, cols: u16, rows: u16) -> Block {
        Block {
            id: id.into(),
            label: None,
            area: CellArea {
                col,
                row,
                cols,
                rows,
            },
            running: true,
            title: None,
            cwd: None,
        }
    }

    /// `a` on the left; on its right `b` over `c` and `d` side by side.
    fn four() -> Vec<Block> {
        vec![
            block("a", 0, 0, 40, 24),
            block("b", 40, 0, 40, 10),
            block("c", 40, 10, 15, 14),
            block("d", 55, 10, 25, 14),
        ]
    }

    fn window(id: &str, blocks: Vec<Block>) -> Window {
        Window {
            id: id.into(),
            label: None,
            size: CellSize { cols: 80, rows: 24 },
            focused: blocks[0].id.clone(),
            blocks,
        }
    }

    fn session(windows: Vec<Window>) -> Session {
        Session {
            id: "s".into(),
            label: None,
            active_window: windows[0].id.clone(),
            windows,
        }
    }

    #[test]
    fn panes_and_lines_fill_the_window() {
        for cell in [(8.0, 16.0), (6.7, 13.3), (11.2, 24.0)] {
            let blocks = four();
            // Room for exactly these cells, and a bit.
            let gap = f64::from(2 * GAP + 2 * PADDING);
            let room = (
                (80.0 * cell.0 + gap).ceil() as i32 + 5,
                (24.0 * cell.1 + gap).ceil() as i32 + 3,
            );
            let (x, y) = Axis::both(&blocks, SIZE, cell, room);
            let rect = |b: &Block| {
                let (l, w) = x.span(b.area.col, b.area.cols);
                let (t, h) = y.span(b.area.row, b.area.rows);
                // Its text fits, but for a rounded pixel of padding.
                assert!(f64::from(w - PADDING) >= f64::from(b.area.cols) * cell.0);
                assert!(f64::from(h - PADDING) >= f64::from(b.area.rows) * cell.1);
                (l, t, l + w, t + h)
            };
            let [a, b, c, d]: [_; 4] = std::array::from_fn(|i| rect(&blocks[i]));
            assert_eq!((a.0, a.1, a.3), (0, 0, room.1));
            assert_eq!((b.0, b.2), (a.2 + LINE, room.0));
            assert_eq!((c.0, c.1, c.3), (b.0, b.3 + LINE, room.1));
            assert_eq!((d.0, d.1), (c.2 + LINE, c.1));
            assert_eq!((d.2, d.3), room);
        }
    }

    #[test]
    fn a_window_larger_than_the_room_runs_off_its_end() {
        let blocks = four();
        let (x, _) = Axis::both(&blocks, SIZE, (8.0, 16.0), (100, 100));
        assert_eq!(x.span(0, 40).0, 0);
        let (start, len) = x.span(55, 25);
        assert!(start > 100 && len >= 25 * 8);
    }

    #[test]
    fn the_viewport_leaves_room_for_the_most_dividers() {
        let cell = (8.0, 16.0);
        let room = (80 * 8 + 2 * PADDING, 24 * 16 + 2 * PADDING);
        assert_eq!(viewport(None, cell, room), SIZE);
        let one = window("1", vec![block("x", 0, 0, 80, 24)]);
        let s = session(vec![one.clone()]);
        assert_eq!(viewport(Some(&s), cell, room), SIZE);
        // Two columns with a divider: 18 pixels, so three cells less.
        let s = session(vec![one, window("2", four())]);
        assert_eq!(viewport(Some(&s), cell, room), (77, 23));
        assert_eq!(viewport(Some(&s), cell, (1, 0)), (1, 1));
    }

    #[test]
    fn dividers_are_between_blocks() {
        let found = dividers(&four(), SIZE);
        let of = |b: &str| -> Vec<_> {
            found
                .iter()
                .filter(|d| d.block == b.into())
                .map(|d| (d.side, d.at, d.along))
                .collect()
        };
        assert_eq!(of("a"), [(Direction::Right, 40, (0, 24))]);
        assert_eq!(of("b"), [(Direction::Down, 10, (40, 40))]);
        assert_eq!(of("c"), [(Direction::Right, 55, (10, 14))]);
        assert_eq!(of("d"), []);
    }

    #[test]
    fn dragging_moves_by_whole_cells() {
        let (x, _) = Axis::both(&four(), SIZE, (8.0, 16.0), (700, 400));
        assert_eq!(x.dragged(40, 3.9), 40);
        assert_eq!(x.dragged(40, 4.1), 41);
        assert_eq!(x.dragged(40, -20.0), 37);
        assert_eq!(x.dragged(40, -9000.0), 0);
        assert_eq!(x.dragged(40, 9000.0), 80);
    }

    #[test]
    fn resizing_finds_a_divider() {
        let blocks = four();
        let go = |b: &str, d| divider_to_move(&blocks, &b.into(), d);
        use Direction::*;
        assert_eq!(go("a", Right), Some((Right, 40, 1)));
        assert_eq!(go("a", Left), Some((Right, 40, -1)));
        // At the right edge the divider on the left moves.
        assert_eq!(go("d", Right), Some((Left, 55, 1)));
        assert_eq!(go("d", Up), Some((Up, 10, -1)));
        assert_eq!(go("a", Down), None);
    }

    #[test]
    fn neighbors_share_a_side() {
        let blocks = four();
        let go = |b: &str, d| neighbor(&blocks, &b.into(), d).map(ToString::to_string);
        use Direction::*;
        // `c` shares more of `a`'s side than `b` does.
        assert_eq!(go("a", Right).as_deref(), Some("c"));
        assert_eq!(go("b", Down).as_deref(), Some("d"));
        assert_eq!(go("c", Up).as_deref(), Some("b"));
        assert_eq!(go("d", Left).as_deref(), Some("c"));
        assert_eq!(go("a", Left), None);
        assert_eq!(go("a", Up), None);
    }

    #[test]
    fn tabs_go_around() {
        let w = |id| window(id, vec![block("x", 0, 0, 80, 24)]);
        let s = session(vec![w("1"), w("2"), w("3")]);
        assert_eq!(window_along(&s, &"3".into(), 1), Some("1".into()));
        assert_eq!(window_along(&s, &"1".into(), -1), Some("3".into()));
        assert_eq!(window_along(&s, &"9".into(), 1), None);
    }
}
